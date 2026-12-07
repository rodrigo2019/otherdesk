//! The screen: capturing this computer's, compressing it as video, and
//! showing another computer's in a window.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub use otherdesk_proto::{Monitor, PointerShape};

use crate::desktops::DesktopId;
use crate::input::{Held, InputEvent, InputInjector, InputSink};
use crate::{PlatformError, Result};

/// A picture of a screen: 4 bytes per pixel in B, G, R, A order, rows top
/// to bottom with nothing between them. Alpha means nothing.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl Frame {
    pub fn new(width: u32, height: u32) -> Self {
        Frame { width, height, bgra: vec![0; width as usize * height as usize * 4] }
    }

    /// One color all over, for tests.
    pub fn filled(width: u32, height: u32, bgra: [u8; 4]) -> Self {
        Frame { width, height, bgra: bgra.repeat(width as usize * height as usize) }
    }

    /// The picture made smaller, the same shape, to fit in `width` by
    /// `height`, each pixel the average of those it covers; as it is if it
    /// fits already.
    pub fn shrink_to_fit(&self, width: u32, height: u32) -> Frame {
        let (w, h) = fit(self.width, self.height, width, height);
        if (w, h) == (self.width, self.height) || self.width == 0 || self.height == 0 {
            return self.clone();
        }
        let (xs, ys) = (spans(self.width as usize, w as usize), spans(self.height as usize, h as usize));
        let stride = self.width as usize * 4;
        let mut out = Frame::new(w, h);
        for (row, &(ya, yb)) in out.bgra.chunks_exact_mut(w as usize * 4).zip(&ys) {
            for (o, &(xa, xb)) in row.as_chunks_mut::<4>().0.iter_mut().zip(&xs) {
                let mut sum = [0u32; 3];
                for y in ya..yb {
                    for p in self.bgra[y * stride + xa * 4..y * stride + xb * 4].as_chunks::<4>().0 {
                        for c in 0..3 {
                            sum[c] += u32::from(p[c]);
                        }
                    }
                }
                let n = ((yb - ya) * (xb - xa)) as u32;
                let [b, g, r] = sum.map(|v| ((v + n / 2) / n) as u8);
                *o = [b, g, r, 255];
            }
        }
        out
    }
}

/// The size a `width` by `height` picture takes to fit in `most_w` by
/// `most_h`, keeping its shape and never growing: at least a pixel each way.
pub fn fit(width: u32, height: u32, most_w: u32, most_h: u32) -> (u32, u32) {
    let (w, h, mw, mh) = (u64::from(width), u64::from(height), u64::from(most_w.max(1)), u64::from(most_h.max(1)));
    if w <= mw && h <= mh || w == 0 || h == 0 {
        return (width, height);
    }
    let (w, h) = if w * mh > h * mw { (mw, (h * mw / w).max(1)) } else { ((w * mh / h).max(1), mh) };
    (w as u32, h as u32)
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame({}x{})", self.width, self.height)
    }
}

/// This computer's screen, as it changes.
pub trait Capture: Send {
    /// Waits up to `timeout` for the screen (or the mouse pointer on it) to
    /// change; true if it did, and [`Capture::frame`] shows it.
    fn next(&mut self, timeout: Duration) -> Result<bool>;
    /// The screen as last captured, pointer included; `None` before the
    /// first capture.
    fn frame(&self) -> Option<&Frame>;
    /// Why the screen can't be captured right now, if it can't.
    fn unavailable(&self) -> Option<&str> {
        None
    }
    /// Where the computer watching put the pointer lately (0 to 65535
    /// across the screen both ways). While it is still there, and has a
    /// standard shape, it is left out of the picture: the watcher shows its
    /// own, which moves without the video's delay.
    fn pointer_put_at(&mut self, _recent: &[(u16, u16)]) {}
    /// The pointer the watcher should show over the picture: `None` while
    /// the real one is in the picture, or hidden.
    fn stand_in_pointer(&self) -> Option<PointerShape> {
        None
    }
    /// This computer's monitors, in the order [`Screens::capture`] numbers
    /// them; empty if it can't tell.
    fn monitors(&self) -> Vec<Monitor> {
        Vec::new()
    }
    /// Which of [`Capture::monitors`] this captures.
    fn showing(&self) -> usize {
        0
    }
    /// Where the monitor it captures is among all of them, for input to
    /// land on it; `None` for the main one.
    fn area(&self) -> Option<ScreenArea> {
        None
    }
}

/// A monitor's place on this computer's desktop, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenArea {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Where a viewer sends the monitor someone picks, by its index in the
/// list it was given.
pub type PickSink = Arc<dyn Fn(usize) + Send + Sync>;

/// Where a viewer asks for small pictures of every monitor, each fitting
/// in the size given, or stops asking with `None`.
pub type ThumbnailSink = Arc<dyn Fn(Option<(u32, u32)>) + Send + Sync>;

/// Compresses frames of one size into a video stream.
pub trait Encoder: Send {
    /// Compressed data for `frame`, possibly empty when the encoder holds it
    /// back for a moment: [`Encoder::pending`] has it then. `keyframe` asks
    /// for a frame that decodes without the ones before it.
    fn encode(&mut self, frame: &Frame, keyframe: bool) -> Result<Vec<u8>>;
    /// Data the encoder finished since the last call.
    fn pending(&mut self) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }
}

/// Turns an encoder's output back into frames.
pub trait Decoder: Send {
    /// The frame `data` completes, if any, `width` by `height` pixels.
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<Frame>>;
}

/// A window showing another computer's screen. Clones of a handle share
/// the window; it closes when the last is dropped.
pub trait Viewer: Send + Sync {
    /// Shows a new picture of the other screen, scaled to fit.
    fn show(&self, frame: Frame);
    /// Shows a line of text instead of the picture (while connecting, say);
    /// an empty one goes back to the picture.
    fn status(&self, text: &str);
    /// Sends the mouse and keyboard input the window catches to `sink`,
    /// or keeps it to itself with `None`.
    fn set_input(&self, sink: Option<InputSink>);
    /// The pointer to show over the picture, standing in for the other
    /// computer's; none while that one is in the picture.
    fn pointer(&self, _shape: Option<PointerShape>) {}
    /// The most pixels the window shows, both ways: no use sending more.
    fn screen_size(&self) -> Option<(u32, u32)> {
        None
    }
    /// The other computer's monitors and which one shows, so the person
    /// can pick another; fewer than two hide the choice.
    fn monitors(&self, _list: &[Monitor], _showing: usize) {}
    /// Where to send the monitor picked, or nowhere with `None`.
    fn set_pick(&self, _pick: Option<PickSink>) {}
    /// Where to ask for small pictures of the monitors, while the person
    /// looks at them to pick one; nowhere with `None`.
    fn set_thumbnails(&self, _ask: Option<ThumbnailSink>) {}
    /// A small, recent picture of monitor `monitor`.
    fn thumbnail(&self, _monitor: usize, _frame: Frame) {}
}

/// Everything screen sharing needs from the OS.
pub trait Screens: Send + Sync {
    /// Captures monitor `monitor` (as [`Capture::monitors`] numbers them),
    /// or the main one with `None` or one that is gone.
    fn capture(&self, monitor: Option<usize>) -> Result<Box<dyn Capture>>;
    fn encoder(&self, width: u32, height: u32) -> Result<Box<dyn Encoder>>;
    fn decoder(&self) -> Result<Box<dyn Decoder>>;
    /// Opens a full-screen window titled `title`, on virtual desktop
    /// `desktop` (without switching to it), or on the one showing now.
    fn viewer(&self, title: &str, desktop: Option<&DesktopId>) -> Result<Arc<dyn Viewer>>;
    /// Replays another computer's input on this screen.
    fn injector(&self) -> Result<Box<dyn InputInjector>>;
    /// A picture of each monitor (as [`Capture::monitors`] numbers them),
    /// made smaller to fit in `most`, pointer left out: cheap enough to
    /// take a few times a second next to a [`Capture`], without disturbing
    /// it.
    fn thumbnails(&self, _most: (u32, u32)) -> Result<Vec<Frame>> {
        Ok(Vec::new())
    }
}

pub fn system_screens() -> Result<Arc<dyn Screens>> {
    #[cfg(windows)]
    {
        Ok(Arc::new(crate::win32::WindowsScreens))
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported)
    }
}

/// The size to send a `width` by `height` screen at: the same shape,
/// no bigger than `most` (the watcher's screen), and even both ways since
/// video encoders work on 2×2 blocks of pixels.
pub fn video_size(width: u32, height: u32, most: Option<(u32, u32)>) -> (u32, u32) {
    let (mut w, mut h) = (u64::from(width), u64::from(height));
    if let Some((mw, mh)) = most.map(|(a, b)| (u64::from(a.max(16)), u64::from(b.max(16))))
        && (w > mw || h > mh)
        && w > 0
        && h > 0
    {
        // Whichever side hits its limit first decides.
        if w * mh > h * mw {
            (w, h) = (mw, (h * mw / w).max(1));
        } else {
            (w, h) = ((w * mh / h).max(1), mh);
        }
    }
    (w as u32 & !1, h as u32 & !1)
}

/// How many threads the color conversions split a picture between.
fn threads() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 16))
}

/// For each of `out` pixels across, the source pixels `from..to` it
/// averages, out of `len`.
fn spans(len: usize, out: usize) -> Vec<(usize, usize)> {
    (0..out)
        .map(|i| {
            let from = (i * len / out).min(len - 1);
            (from, ((i + 1) * len / out).clamp(from + 1, len))
        })
        .collect()
}

// BT.709 in limited range, the usual for HD video, in 8.8 fixed point.
// Both ends convert with these, so colors come back as they were.

/// Converts `frame` to NV12 at `width` by `height` (both even, no bigger
/// than the frame), averaging the pixels each one covers: a plane of Y,
/// then one of interleaved U and V at half resolution. Split between
/// threads, as it is a big part of the time a picture takes.
pub fn bgra_to_nv12(frame: &Frame, width: u32, height: u32, out: &mut Vec<u8>) {
    let (w, h) = (width as usize, height as usize);
    out.resize(w * h * 3 / 2, 0);
    if w == 0 || h == 0 || frame.width == 0 || frame.height == 0 {
        return;
    }
    let (luma, chroma) = out.split_at_mut(w * h);
    let (xs, ys) = (spans(frame.width as usize, w), spans(frame.height as usize, h));
    let stride = frame.width as usize * 4;
    // Rows go in pairs, which share a row of chroma.
    let pairs = (h / 2).div_ceil(threads()).max(1);
    std::thread::scope(|scope| {
        let parts = luma.chunks_mut(2 * w * pairs).zip(chroma.chunks_mut(w * pairs)).enumerate();
        for (part, (luma, chroma)) in parts {
            let (xs, ys) = (&xs, &ys);
            scope.spawn(move || {
                let mut rgb = vec![[0i32; 3]; 2 * w];
                for (pair, (luma, uv)) in luma.chunks_mut(2 * w).zip(chroma.chunks_mut(w)).enumerate() {
                    let y0 = (part * pairs + pair) * 2;
                    for r in 0..2 {
                        let (ya, yb) = ys[y0 + r];
                        for (x, &(xa, xb)) in xs.iter().enumerate() {
                            let mut sum = [0i32; 3];
                            for y in ya..yb {
                                let row = &frame.bgra[y * stride + xa * 4..y * stride + xb * 4];
                                for p in row.as_chunks::<4>().0 {
                                    sum[0] += i32::from(p[2]);
                                    sum[1] += i32::from(p[1]);
                                    sum[2] += i32::from(p[0]);
                                }
                            }
                            let n = ((yb - ya) * (xb - xa)) as i32;
                            let [r_, g, b] = if n == 1 { sum } else { sum.map(|v| (v + n / 2) / n) };
                            rgb[r * w + x] = [r_, g, b];
                            luma[r * w + x] = (((47 * r_ + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
                        }
                    }
                    for x in 0..w / 2 {
                        let mut sum = [0i32; 3];
                        for i in [2 * x, 2 * x + 1, w + 2 * x, w + 2 * x + 1] {
                            for c in 0..3 {
                                sum[c] += rgb[i][c];
                            }
                        }
                        let [r, g, b] = sum.map(|v| (v + 2) / 4);
                        uv[x * 2] = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128) as u8;
                        uv[x * 2 + 1] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
                    }
                }
            });
        }
    });
}

/// Converts NV12 (`pitch` bytes per row, chroma starting at row
/// `chroma_row`) to a `width` by `height` frame, split between threads.
pub fn nv12_to_bgra(nv12: &[u8], pitch: usize, chroma_row: usize, width: u32, height: u32) -> Frame {
    let (w, h) = (width as usize, height as usize);
    let mut frame = Frame::new(width, height);
    if w == 0 || h == 0 {
        return frame;
    }
    let chroma = &nv12[pitch * chroma_row..];
    let rows = h.div_ceil(threads()).max(1);
    std::thread::scope(|scope| {
        for (part, out) in frame.bgra.chunks_mut(w * 4 * rows).enumerate() {
            scope.spawn(move || {
                for (i, out) in out.chunks_exact_mut(w * 4).enumerate() {
                    let y = part * rows + i;
                    let luma = &nv12[y * pitch..y * pitch + w];
                    let uv = &chroma[(y / 2) * pitch..];
                    for (x, o) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let c = 298 * (i32::from(luma[x]) - 16);
                        let d = i32::from(uv[x & !1]) - 128;
                        let e = i32::from(uv[x | 1]) - 128;
                        o[0] = ((c + 541 * d + 128) >> 8).clamp(0, 255) as u8;
                        o[1] = ((c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
                        o[2] = ((c + 459 * e + 128) >> 8).clamp(0, 255) as u8;
                        o[3] = 255;
                    }
                }
            });
        }
    });
    frame
}

/// Screens in memory, for tests: the "screen" is a frame the test sets,
/// the "video" is the raw pixels, and viewers keep what they were shown.
#[derive(Clone, Default)]
pub struct MemoryScreens(Arc<Mutex<MemoryScreensState>>);

#[derive(Default)]
struct MemoryScreensState {
    screen: Option<Frame>,
    changes: u64,
    viewers: Vec<Arc<MemoryViewer>>,
    injected: Vec<InputEvent>,
}

impl MemoryScreens {
    pub fn new() -> Self {
        Self::default()
    }

    /// What this computer's screen shows now.
    pub fn set_screen(&self, frame: Frame) {
        let mut st = self.lock();
        st.screen = Some(frame);
        st.changes += 1;
    }

    /// Input replayed on this "screen" so far.
    pub fn injected(&self) -> Vec<InputEvent> {
        self.lock().injected.clone()
    }

    /// Every viewer opened so far, oldest first.
    pub fn viewers(&self) -> Vec<Arc<MemoryViewer>> {
        self.lock().viewers.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryScreensState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Screens for MemoryScreens {
    fn capture(&self, _monitor: Option<usize>) -> Result<Box<dyn Capture>> {
        Ok(Box::new(MemoryCapture { screens: self.clone(), seen: 0, frame: None }))
    }

    fn encoder(&self, _width: u32, _height: u32) -> Result<Box<dyn Encoder>> {
        Ok(Box::new(RawCodec))
    }

    fn decoder(&self) -> Result<Box<dyn Decoder>> {
        Ok(Box::new(RawCodec))
    }

    fn viewer(&self, title: &str, desktop: Option<&DesktopId>) -> Result<Arc<dyn Viewer>> {
        let v = Arc::new(MemoryViewer {
            title: title.to_owned(),
            desktop: desktop.cloned(),
            state: Mutex::new((None, String::new())),
            input: Mutex::new(None),
            pointer: Mutex::new(None),
            thumbnails: Mutex::default(),
        });
        self.lock().viewers.push(v.clone());
        Ok(v)
    }

    fn injector(&self) -> Result<Box<dyn InputInjector>> {
        Ok(Box::new(MemoryInjector(self.clone(), Held::default())))
    }

    fn thumbnails(&self, most: (u32, u32)) -> Result<Vec<Frame>> {
        Ok(self.lock().screen.iter().map(|f| f.shrink_to_fit(most.0, most.1)).collect())
    }
}

/// Records what it replays, letting go of what is still held at the end
/// as the real one does.
struct MemoryInjector(MemoryScreens, Held);

impl InputInjector for MemoryInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        if self.1.track(event) {
            self.0.lock().injected.push(event.clone());
        }
        Ok(())
    }
}

impl Drop for MemoryInjector {
    fn drop(&mut self) {
        let released = self.1.release_all();
        self.0.lock().injected.extend(released);
    }
}

struct MemoryCapture {
    screens: MemoryScreens,
    seen: u64,
    frame: Option<Frame>,
}

impl Capture for MemoryCapture {
    fn next(&mut self, timeout: Duration) -> Result<bool> {
        let st = self.screens.lock();
        if st.changes == self.seen {
            drop(st);
            std::thread::sleep(timeout.min(Duration::from_millis(10)));
            return Ok(false);
        }
        self.seen = st.changes;
        self.frame = st.screen.clone();
        Ok(true)
    }

    fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }
}

struct RawCodec;

impl Encoder for RawCodec {
    fn encode(&mut self, frame: &Frame, _keyframe: bool) -> Result<Vec<u8>> {
        Ok(frame.bgra.clone())
    }
}

impl Decoder for RawCodec {
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<Frame>> {
        if data.len() != width as usize * height as usize * 4 {
            return Err(PlatformError::Os("not a raw frame".into()));
        }
        Ok(Some(Frame { width, height, bgra: data.to_vec() }))
    }
}

/// A viewer in memory: the last frame and status it was given.
pub struct MemoryViewer {
    pub title: String,
    pub desktop: Option<DesktopId>,
    state: Mutex<(Option<Frame>, String)>,
    input: Mutex<Option<InputSink>>,
    pointer: Mutex<Option<PointerShape>>,
    /// Where it asks for thumbnails, and the ones it got, by monitor.
    thumbnails: Mutex<(Option<ThumbnailSink>, Vec<Option<Frame>>)>,
}

impl MemoryViewer {
    pub fn frame(&self) -> Option<Frame> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0.clone()
    }

    pub fn pointer_shape(&self) -> Option<PointerShape> {
        *self.pointer.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status_text(&self) -> String {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1.clone()
    }

    /// Plays the person opening (`Some`, the size wanted) or closing the
    /// choice of monitors: true if the window had somewhere to ask.
    pub fn ask_thumbnails(&self, size: Option<(u32, u32)>) -> bool {
        let ask = self.thumbnails.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
        ask.map(|ask| ask(size)).is_some()
    }

    /// The latest thumbnail of each monitor, as far as any came.
    pub fn thumbnails(&self) -> Vec<Option<Frame>> {
        self.thumbnails.lock().unwrap_or_else(|e| e.into_inner()).1.clone()
    }

    /// Plays the person using mouse or keyboard on the window: true if the
    /// window was sending its input somewhere.
    pub fn input(&self, event: InputEvent) -> bool {
        let sink = self.input.lock().unwrap_or_else(|e| e.into_inner()).clone();
        sink.map(|sink| sink(event)).is_some()
    }
}

impl Viewer for MemoryViewer {
    fn show(&self, frame: Frame) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0 = Some(frame);
    }

    fn status(&self, text: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1 = text.to_owned();
    }

    fn set_input(&self, sink: Option<InputSink>) {
        *self.input.lock().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    fn pointer(&self, shape: Option<PointerShape>) {
        *self.pointer.lock().unwrap_or_else(|e| e.into_inner()) = shape;
    }

    fn set_thumbnails(&self, ask: Option<ThumbnailSink>) {
        self.thumbnails.lock().unwrap_or_else(|e| e.into_inner()).0 = ask;
    }

    fn thumbnail(&self, monitor: usize, frame: Frame) {
        let list = &mut self.thumbnails.lock().unwrap_or_else(|e| e.into_inner()).1;
        if list.len() <= monitor {
            list.resize(monitor + 1, None);
        }
        list[monitor] = Some(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_survive_nv12_both_ways() {
        // Flat colors come back within a step or two of where they were.
        for bgra in [[0, 0, 0, 255], [255, 255, 255, 255], [30, 120, 220, 255], [200, 40, 90, 255]] {
            let frame = Frame::filled(4, 2, bgra);
            let mut nv12 = Vec::new();
            bgra_to_nv12(&frame, 4, 2, &mut nv12);
            let back = nv12_to_bgra(&nv12, 4, 2, 4, 2);
            for (a, b) in frame.bgra.iter().zip(&back.bgra) {
                assert!(a.abs_diff(*b) <= 3, "{bgra:?} came back as {:?}", &back.bgra[..4]);
            }
        }
    }

    #[test]
    fn odd_sizes_are_cut_to_even() {
        assert_eq!(video_size(1367, 769, None), (1366, 768));
        let frame = Frame::filled(3, 3, [10, 20, 30, 255]);
        let mut nv12 = Vec::new();
        bgra_to_nv12(&frame, 2, 2, &mut nv12);
        assert_eq!(nv12.len(), 6);
    }

    #[test]
    fn big_screens_are_sent_at_the_watchers_size() {
        // A 16:10 notebook on a Full HD screen: as tall as the screen.
        assert_eq!(video_size(2880, 1800, Some((1920, 1080))), (1728, 1080));
        // A wide screen on a narrower one: as wide.
        assert_eq!(video_size(3440, 1440, Some((1920, 1080))), (1920, 802));
        // Never bigger than it is.
        assert_eq!(video_size(1280, 720, Some((1920, 1080))), (1280, 720));
    }

    #[test]
    fn shrinking_averages_the_pixels() {
        // Six columns, two black then four white, shrunk to four: the
        // second covers a black and a white one and comes out grey.
        let mut frame = Frame::filled(6, 4, [0, 0, 0, 255]);
        for y in 0..4 {
            for x in 2..6 {
                frame.bgra[(y * 6 + x) * 4..(y * 6 + x) * 4 + 3].fill(255);
            }
        }
        let mut nv12 = Vec::new();
        bgra_to_nv12(&frame, 4, 2, &mut nv12);
        let back = nv12_to_bgra(&nv12, 4, 2, 4, 2);
        let grey = |x: usize| back.bgra[x * 4 + 1];
        assert!(grey(0) < 5 && grey(2) > 250 && grey(3) > 250, "{:?}", &back.bgra[..16]);
        assert!((100..160).contains(&grey(1)), "{:?}", &back.bgra[..16]);
    }

    #[test]
    fn thumbnails_keep_the_shape_and_average() {
        assert_eq!(fit(2880, 1800, 320, 200), (320, 200));
        assert_eq!(fit(1920, 1080, 320, 200), (320, 180));
        assert_eq!(fit(1080, 1920, 320, 200), (112, 200));
        assert_eq!(fit(100, 50, 320, 200), (100, 50));
        // Left half black, right half white, shrunk to 2 by 1.
        let mut frame = Frame::filled(8, 4, [0, 0, 0, 255]);
        for y in 0..4 {
            for x in 4..8 {
                frame.bgra[(y * 8 + x) * 4..(y * 8 + x) * 4 + 3].fill(255);
            }
        }
        let small = frame.shrink_to_fit(2, 2);
        assert_eq!((small.width, small.height), (2, 1));
        assert_eq!(small.bgra, [0, 0, 0, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn tall_pictures_convert_in_parts_the_same() {
        // More rows than threads, of uneven counts: every row is converted.
        let frame = Frame::filled(64, 66, [30, 120, 220, 255]);
        let mut nv12 = Vec::new();
        bgra_to_nv12(&frame, 64, 66, &mut nv12);
        let back = nv12_to_bgra(&nv12, 64, 66, 64, 66);
        for (a, b) in frame.bgra.iter().zip(&back.bgra) {
            assert!(a.abs_diff(*b) <= 3);
        }
    }
}
