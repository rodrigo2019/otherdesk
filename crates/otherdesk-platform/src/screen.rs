//! The screen: capturing this computer's, compressing it as video, and
//! showing another computer's in a window.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub use otherdesk_proto::{Acceleration, Engine, Monitor, OwnMonitors, PointerShape, Side, VideoCodec, VideoFormat};

use crate::desktops::DesktopId;
use crate::input::{Held, InputEvent, InputInjector, InputSink, Shortcut};
use crate::sound::{SoundCapture, SoundPlayer};
use crate::{PlatformError, Result};

/// A picture of a screen: 4 bytes per pixel in B, G, R, A order, rows top
/// to bottom with nothing between them. Alpha means nothing.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// The longest side, and the most pixels, of a picture another computer may
/// send: more than an 8K screen (7680×4320), held either way.
const MOST_SIDE: u32 = 16_384;
const MOST_PIXELS: u64 = 8192 * 8192;

impl Frame {
    /// Whether a screen could be this size, before making room for a
    /// picture that says it is.
    pub fn plausible(width: u32, height: u32) -> bool {
        (1..=MOST_SIDE).contains(&width)
            && (1..=MOST_SIDE).contains(&height)
            && u64::from(width) * u64::from(height) <= MOST_PIXELS
    }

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

/// Keep accelerated pictures on their device through encode or presentation.
pub enum VideoFrame {
    Cpu(Frame),
    #[cfg(windows)]
    Gpu(crate::win32::codec::GpuFrame),
}

impl VideoFrame {
    /// Marks where the picture's decoding ends: a graphics chip may still
    /// be decoding it when the decoder hands it over. Take it before giving
    /// the decoder the next picture.
    pub fn decoding(&self) -> Decoding {
        match self {
            VideoFrame::Cpu(_) => Decoding::default(),
            #[cfg(windows)]
            VideoFrame::Gpu(f) => Decoding { mark: f.mark() },
        }
    }
}

/// See [`VideoFrame::decoding`].
#[derive(Default)]
pub struct Decoding {
    #[cfg(windows)]
    mark: Option<crate::win32::codec::GpuMark>,
}

impl Decoding {
    /// Waits, until `until` at the latest, for the picture to be whole.
    /// True once it is.
    pub fn wait(&self, until: std::time::Instant) -> bool {
        #[cfg(windows)]
        if let Some(mark) = &self.mark {
            return mark.wait(until);
        }
        let _ = until;
        true
    }
}

/// A virtual display, for a stream. Once let go of it stays on a while, for
/// the watcher to come back to.
pub trait HeldDisplay: Send + Sync {
    /// Which of the monitors it is, as [`Screens::capture`] numbers them;
    /// `None` if it can't tell.
    fn monitor(&self) -> Option<usize>;
    /// Whether the watcher looks at it now, as it does at first.
    fn watched(&self, yes: bool);
    /// It was turned off: nobody watched, and someone uses this computer.
    fn gone(&self) -> bool;
}

/// This computer's screen, as it changes.
pub trait Capture: Send {
    /// Interval between distinct source pictures, excluding pointer updates.
    fn frame_interval(&self) -> Option<Duration> {
        None
    }
    fn set_gpu(&mut self, _enabled: bool) {}
    fn size(&self) -> Option<(u32, u32)> {
        self.frame().map(|f| (f.width, f.height))
    }
    fn texture(&mut self, _width: u32, _height: u32) -> Option<VideoFrame> {
        None
    }
    fn cpu_frame(&mut self) -> Option<&Frame> {
        self.frame()
    }
    /// Time spent converting the last texture, if measured.
    fn conversion_time(&self) -> Option<Duration> {
        None
    }
    /// Active output frequency, not a nominal maximum or a guess.
    fn refresh_hz(&self) -> Option<u32> {
        None
    }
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
    /// own, which moves without the video's delay. The trail goes on
    /// growing while [`Capture::next`] waits, so it is looked at each time.
    fn pointer_put_at(&mut self, _trail: &PointerTrail) {}
    /// The pointer the watcher should show over the picture: `None` while
    /// the real one is in the picture (Windows may draw it there itself),
    /// or hidden.
    fn stand_in_pointer(&self) -> Option<PointerShape> {
        None
    }
    /// Whether the real pointer shows where the watcher put it lately (so
    /// it sees its moves take effect, in the picture or stood in for).
    fn pointer_follows(&self) -> bool {
        true
    }
    /// Switches the monitor it captures, while this lasts, to the display
    /// mode of its own that suits a watcher's `screen` (in pixels) best,
    /// if it has one better than now: `screen`'s shape, or nearer it, so
    /// the picture fills it with no black bars, at about the size it had,
    /// so the desktop and its scale stay much as they were. The mode in
    /// use before comes back when the capture ends.
    fn match_screen(&mut self, _screen: (u32, u32)) {}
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

/// How far in from the edge it came through a drag carried on to another
/// monitor lands, as a share of that monitor: in enough not to be on the
/// edge, so it isn't carried straight back.
const LANDING_IN: f64 = 0.03;

/// Where a drag held against an edge of monitor `showing` goes on, the
/// way the pointer passes from one monitor to the next on the computer
/// itself: the monitor that touches it there, and where on that one (0 to
/// 1 across and down), just in from the edge it came through. `at` is the
/// pointer in a picture of the monitor `size` big; on or past its edge
/// counts as against it. `None` away from the edges, where no monitor
/// touches that one, or where their places aren't known.
pub fn crossing(monitors: &[Monitor], showing: usize, at: (i32, i32), size: (i32, i32)) -> Option<(usize, (f64, f64))> {
    let a = monitors.get(showing)?;
    let (ax, ay) = a.place?;
    let (w, h) = (size.0.max(1), size.1.max(1));
    let (x, y) = at;
    // Where along each way, in the monitor's own pixels.
    let share = |v: i32, len: i32| (f64::from(v.clamp(0, len - 1)) + 0.5) / f64::from(len);
    let across = ax + (share(x, w) * f64::from(a.width)) as i32;
    let down = ay + (share(y, h) * f64::from(a.height)) as i32;
    let sides = [
        (x <= 0, Side::Left, down),
        (x >= w - 1, Side::Right, down),
        (y <= 0, Side::Top, across),
        (y >= h - 1, Side::Bottom, across),
    ];
    sides.into_iter().filter(|(on, _, _)| *on).find_map(|(_, side, along)| {
        let to = Monitor::beside(monitors, showing, side, along)?;
        let b = monitors[to];
        let (bx, by) = b.place?;
        let into =
            |v: i32, start: i32, len: u16| ((f64::from(v - start) + 0.5) / f64::from(len.max(1))).clamp(0.0, 1.0);
        let landing = match side {
            Side::Left => (1.0 - LANDING_IN, into(along, by, b.height)),
            Side::Right => (LANDING_IN, into(along, by, b.height)),
            Side::Top => (into(along, bx, b.width), 1.0 - LANDING_IN),
            Side::Bottom => (into(along, bx, b.width), LANDING_IN),
        };
        Some((to, landing))
    })
}

/// Where the computer watching put the pointer lately (0 to 65535 across
/// the screen both ways), latest last: shared by who moves it and who
/// captures it.
pub type PointerTrail = Arc<Mutex<VecDeque<(u16, u16)>>>;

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

/// Where a viewer sends the person's choice to hear the other computer's
/// sound (`true`) or mute it.
pub type SoundSink = Arc<dyn Fn(bool) + Send + Sync>;

/// Where a viewer sends the person's choice to keep the connection's
/// numbers on the screen (`true`) or not.
pub type PinSink = Arc<dyn Fn(bool) + Send + Sync>;

/// How to compress a screen as video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoOptions {
    pub format: VideoFormat,
    pub rate: Rate,
    /// The quantizer for a picture that stopped changing, encoded again to
    /// sharpen it: lower is sharper (and bigger).
    pub still_qp: u8,
}

/// How much data pictures may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rate {
    /// Every picture quantized the same (0 is finest, 51 coarsest): as
    /// much data as it takes to keep that quality.
    Quality { qp: u8 },
    /// About this many bits a second, whatever the picture.
    Bitrate(u32),
}

impl Default for VideoOptions {
    fn default() -> Self {
        VideoOptions { format: VideoFormat::default(), rate: Rate::Bitrate(15_000_000), still_qp: 20 }
    }
}

/// Compresses frames of one size into a video stream.
pub trait Encoder: Send {
    /// Consume the notification that this submission started a new chain
    /// with a keyframe, superseding any unsent work from the old instance.
    fn take_restart(&mut self) -> bool {
        false
    }
    /// The selected input type can consume an NV12 texture directly.
    fn accepts_texture(&self) -> bool {
        false
    }
    fn engine(&self) -> Engine {
        Engine::Unknown
    }
    /// Color conversion within the most recent encode call, if timed.
    fn conversion_time(&self) -> Option<Duration> {
        None
    }
    fn encode_video(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<u8>> {
        match frame {
            VideoFrame::Cpu(f) => self.encode(f, keyframe),
            #[cfg(windows)]
            VideoFrame::Gpu(f) => self.encode(&f.to_cpu()?, keyframe),
        }
    }
    /// Compressed data for `frame`, possibly empty when the encoder holds it
    /// back for a moment: [`Encoder::pending`] has it then. `keyframe` asks
    /// for a frame that decodes without the ones before it.
    fn encode(&mut self, frame: &Frame, keyframe: bool) -> Result<Vec<u8>>;
    /// Data the encoder finished since the last call.
    fn pending(&mut self) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }
    /// The pictures from now on are the same one, encoded again to make
    /// it sharper (`true`), or the screen changes again (`false`).
    fn sharpen(&mut self, _still: bool) {}
    /// Change a quality-mode encoder in place, retaining reference frames.
    /// False when the driver cannot apply it to every part of the picture.
    fn set_qp(&mut self, _qp: u8) -> bool {
        false
    }
    /// How the data it makes is compressed.
    fn format(&self) -> VideoFormat {
        VideoFormat::default()
    }
}

/// Turns an encoder's output back into frames.
pub trait Decoder: Send {
    fn set_fps(&mut self, _fps: u32) {}
    fn engine(&self) -> Engine {
        Engine::Unknown
    }
    /// Color conversion within the most recent decode call, if timed.
    fn conversion_time(&self) -> Option<Duration> {
        None
    }
    fn decode_video(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<VideoFrame>> {
        self.decode(data, width, height).map(|f| f.map(VideoFrame::Cpu))
    }
    /// The frame `data` completes, if any, `width` by `height` pixels.
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<Frame>>;
}

/// How the connection behind a viewer is doing, for it to show while the
/// person looks at the other computer: a signal meter and a line or two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    /// Bars the meter fills, of 4; 0 before the connection is measured.
    pub bars: u8,
    /// In words: "Excellent connection".
    pub words: String,
    /// In numbers, for those who want them: "4 ms · 18 Mbit/s · 60 fps".
    pub detail: String,
}

/// A window showing another computer's screen. Clones of a handle share
/// the window; it closes when the last is dropped.
pub trait Viewer: Send + Sync {
    /// Consume a request to recover a lost picture. Set before `done(false)`
    /// only for a local presentation failure, never for a queue drop. Request
    /// once per failure episode and rearm after a successful presentation.
    fn take_keyframe_request(&self) -> bool {
        false
    }
    /// Time in presentation, published before the completion callback.
    fn last_present(&self) -> Option<Duration> {
        None
    }
    /// Frequency of the display presenting this window.
    fn refresh_hz(&self) -> Option<u32> {
        None
    }
    fn present_video(&self, frame: VideoFrame, done: Box<dyn FnOnce(bool) + Send>) {
        match frame {
            VideoFrame::Cpu(f) => self.present(f, done),
            #[cfg(windows)]
            VideoFrame::Gpu(f) => match f.to_cpu() {
                Ok(f) => self.present(f, done),
                Err(_) => done(false),
            },
        }
    }
    /// Shows a new picture of the other screen, scaled to fit.
    fn show(&self, frame: Frame);
    /// Report whether a queued picture reached presentation.
    fn present(&self, frame: Frame, done: Box<dyn FnOnce(bool) + Send>) {
        self.show(frame);
        done(true);
    }
    /// Shows a line of text instead of the picture (while connecting, say);
    /// an empty one goes back to the picture.
    fn status(&self, text: &str);
    /// Sends the mouse and keyboard input the window catches to `sink`,
    /// or keeps it to itself with `None`.
    fn set_input(&self, sink: Option<InputSink>);
    /// Release local game controls even when a desktop switch skips a focus notification.
    fn leave_desktop(&self) {}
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
    /// The shortcuts the other computer can do, offered as buttons while
    /// the window sends its input; none hides them.
    fn shortcuts(&self, _offered: &[Shortcut]) {}
    /// Whether the other computer's sound plays here (`Some(true)`) or is
    /// muted, offered as a button; `None` hides it (that computer doesn't
    /// share its sound).
    fn sound(&self, _playing: Option<bool>) {}
    /// Where to send the person's choice to hear or mute the other
    /// computer's sound, or nowhere with `None`.
    fn set_sound(&self, _choose: Option<SoundSink>) {}
    /// How the connection is doing, about once a second while streaming;
    /// `None` once it ends.
    fn signal(&self, _signal: Option<Signal>) {}
    /// Whether how the connection is doing stays on the screen, over a
    /// corner of the picture, while streaming (and not only in the notch);
    /// the notch offers it as a button.
    fn pin_signal(&self, _pinned: bool) {}
    /// Where to send the person's choice to keep it on the screen or not,
    /// or nowhere with `None`.
    fn set_pin_signal(&self, _choose: Option<PinSink>) {}
}

/// Everything screen sharing needs from the OS.
pub trait Screens: Send + Sync {
    /// Captures monitor `monitor` (as [`Capture::monitors`] numbers them),
    /// or the main one with `None` or one that is gone.
    fn capture(&self, monitor: Option<usize>) -> Result<Box<dyn Capture>>;
    /// An encoder for `width` by `height` pictures; an error if this
    /// computer can't make `options.format`.
    fn encoder(&self, width: u32, height: u32, options: &VideoOptions) -> Result<Box<dyn Encoder>>;
    fn decoder(&self, format: VideoFormat) -> Result<Box<dyn Decoder>>;
    /// Software-only mode must apply to both halves of a full-color stream.
    fn encoder_with(
        &self,
        width: u32,
        height: u32,
        options: &VideoOptions,
        acceleration: Acceleration,
        _fps: u32,
    ) -> Result<Box<dyn Encoder>> {
        if acceleration == Acceleration::Disabled && options.format.codec != VideoCodec::Lossless {
            return Err(PlatformError::Unsupported);
        }
        self.encoder(width, height, options)
    }
    fn decoder_with(&self, format: VideoFormat, acceleration: Acceleration) -> Result<Box<dyn Decoder>> {
        if acceleration == Acceleration::Disabled && format.codec != VideoCodec::Lossless {
            return Err(PlatformError::Unsupported);
        }
        self.decoder(format)
    }
    /// The codecs this computer can decode, best first.
    fn decoders(&self) -> Vec<VideoCodec> {
        vec![VideoCodec::H264]
    }
    /// Opens a full-screen window titled `title`, on virtual desktop
    /// `desktop` (without switching to it), or on the one showing now.
    fn viewer(&self, title: &str, desktop: Option<&DesktopId>) -> Result<Arc<dyn Viewer>>;
    /// Replays another computer's input on this screen.
    fn injector(&self) -> Result<Box<dyn InputInjector>>;
    /// Gives this computer a virtual display of `size` at `hz` for a
    /// stream, its own monitors as `own` says. Streams that ask at the same
    /// time share one. An error, with everything as it was, where it can't.
    fn virtual_display(&self, _size: (u32, u32), _hz: u32, _own: OwnMonitors) -> Result<Box<dyn HeldDisplay>> {
        Err(PlatformError::Unsupported)
    }
    /// For a stream that shows this computer's own monitors: takes away a
    /// virtual display kept for one who may come back. True if it did.
    fn own_monitors(&self) -> bool {
        false
    }
    /// A picture of each monitor (as [`Capture::monitors`] numbers them),
    /// made smaller to fit in `most`, pointer left out: cheap enough to
    /// take a few times a second next to a [`Capture`], without disturbing
    /// it.
    fn thumbnails(&self, _most: (u32, u32)) -> Result<Vec<Frame>> {
        Ok(Vec::new())
    }
    /// Captures the sound this computer plays, for a computer watching its
    /// screen to hear.
    fn sound(&self) -> Result<Box<dyn SoundCapture>> {
        Err(PlatformError::Unsupported)
    }
    /// Plays another computer's sound here.
    fn speakers(&self) -> Result<Box<dyn SoundPlayer>> {
        Err(PlatformError::Unsupported)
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

/// For each of `out` pixels across, the source pixels `from..to` it
/// averages, out of `len` (for thumbnails, where speed beats exactness).
fn spans(len: usize, out: usize) -> Vec<(usize, usize)> {
    (0..out)
        .map(|i| {
            let from = (i * len / out).min(len - 1);
            (from, ((i + 1) * len / out).clamp(from + 1, len))
        })
        .collect()
}

/// How many threads the color conversions split a picture between.
pub(crate) fn threads() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 16))
}

/// How each of `out` pixels across is made from `len` source pixels: the
/// ones it covers, each weighed by how much of it it covers (out of 4096).
/// That is the exact average of the area, so a picture made smaller keeps
/// its lines where they were, without the jagged steps of picking whole
/// pixels.
struct Taps {
    first: Vec<usize>,
    count: Vec<usize>,
    weights: Vec<u32>,
    per: usize,
}

const ONE: u32 = 4096;

impl Taps {
    fn new(len: usize, out: usize) -> Taps {
        let per = len.div_ceil(out) + 1;
        let (mut first, mut count, mut weights) =
            (Vec::with_capacity(out), Vec::with_capacity(out), vec![0; out * per]);
        for i in 0..out {
            // Positions in 1/out of a source pixel, so all are whole.
            let (a, b) = (i * len, (i + 1) * len);
            let f = a / out;
            let ws = &mut weights[i * per..(i + 1) * per];
            let mut n = 0;
            for (k, w) in ws.iter_mut().enumerate() {
                let s = (f + k) * out;
                let cover = (s + out).min(b).saturating_sub(s.max(a));
                if cover == 0 || f + k >= len {
                    break;
                }
                *w = ((cover as u64 * u64::from(ONE) + len as u64 / 2) / len as u64) as u32;
                n = k + 1;
            }
            // Rounding may leave the sum a little off: the biggest takes it.
            let sum: u32 = ws.iter().sum();
            let big = (0..n).max_by_key(|&k| ws[k]).unwrap_or(0);
            ws[big] = (ws[big] + ONE).saturating_sub(sum);
            first.push(f);
            count.push(n.max(1));
        }
        Taps { first, count, weights, per }
    }

    fn at(&self, i: usize) -> (usize, &[u32]) {
        (self.first[i], &self.weights[i * self.per..i * self.per + self.count[i]])
    }
}

/// Makes `frame` smaller (or keeps its size), a row at a time, in R, G, B.
struct Scaler<'a> {
    frame: &'a Frame,
    xs: Taps,
    ys: Taps,
    same: bool,
}

impl<'a> Scaler<'a> {
    fn new(frame: &'a Frame, w: usize, h: usize) -> Self {
        let (sw, sh) = (frame.width as usize, frame.height as usize);
        Scaler { frame, xs: Taps::new(sw, w), ys: Taps::new(sh, h), same: (sw, sh) == (w, h) }
    }

    /// Output row `y` into `out`; `sums` is room for a source row.
    fn row(&self, y: usize, sums: &mut Vec<u32>, out: &mut [[i32; 3]]) {
        let stride = self.frame.width as usize * 4;
        if self.same {
            let row = &self.frame.bgra[y * stride..(y + 1) * stride];
            for (o, p) in out.iter_mut().zip(row.as_chunks::<4>().0) {
                *o = [i32::from(p[2]), i32::from(p[1]), i32::from(p[0])];
            }
            return;
        }
        // Down the columns first, then across.
        let (first, wy) = self.ys.at(y);
        sums.clear();
        sums.resize(self.frame.width as usize * 3, 0);
        for (k, &w) in wy.iter().enumerate() {
            let row = &self.frame.bgra[(first + k) * stride..(first + k + 1) * stride];
            for (s, p) in sums.as_chunks_mut::<3>().0.iter_mut().zip(row.as_chunks::<4>().0) {
                s[0] += u32::from(p[2]) * w;
                s[1] += u32::from(p[1]) * w;
                s[2] += u32::from(p[0]) * w;
            }
        }
        let sums = sums.as_chunks::<3>().0;
        for (x, o) in out.iter_mut().enumerate() {
            let (first, wx) = self.xs.at(x);
            let mut acc = [0u32; 3];
            for (k, &w) in wx.iter().enumerate() {
                let s = &sums[first + k];
                for c in 0..3 {
                    // A 12-bit weight on a 16-bit sum fits in 32 bits.
                    acc[c] += (s[c] >> 4) * w;
                }
            }
            *o = acc.map(|v| ((v + (1 << 19)) >> 20) as i32);
        }
    }
}

/// How each of `out` pixels is made from 2 × `support` of `len` source
/// pixels around it when a picture is made bigger: `kernel` gives the
/// weight of a pixel at a distance, the sum of each one's is [`ONE`].
struct Spread {
    taps: usize,
    index: Vec<usize>,
    weights: Vec<i32>,
}

impl Spread {
    fn new(len: usize, out: usize, support: usize, kernel: fn(f64) -> f64) -> Self {
        let taps = 2 * support;
        let (mut index, mut weights) = (Vec::with_capacity(out * taps), Vec::with_capacity(out * taps));
        for i in 0..out {
            // The centre of output pixel `i`, in source pixels.
            let c = (i as f64 + 0.5) * len as f64 / out as f64 - 0.5;
            let first = c.floor() as isize - (support as isize - 1);
            let ws: Vec<f64> = (0..taps).map(|k| kernel(c - (first + k as isize) as f64)).collect();
            let sum: f64 = ws.iter().sum();
            let mut fixed: Vec<i32> = ws.iter().map(|w| (w / sum * f64::from(ONE)).round() as i32).collect();
            // Rounding may leave the sum a little off: the biggest takes it.
            let big = (0..taps).max_by(|&a, &b| ws[a].total_cmp(&ws[b])).unwrap_or(0);
            fixed[big] += ONE as i32 - fixed.iter().sum::<i32>();
            for k in 0..taps {
                index.push((first + k as isize).clamp(0, len as isize - 1) as usize);
            }
            weights.extend(fixed);
        }
        Spread { taps, index, weights }
    }

    fn at(&self, i: usize) -> impl Iterator<Item = (usize, i32)> + '_ {
        let r = i * self.taps..(i + 1) * self.taps;
        self.index[r.clone()].iter().copied().zip(self.weights[r].iter().copied())
    }
}

/// Catmull-Rom: sharp edges with little ringing, the usual choice for
/// text made bigger.
pub(crate) fn catmull_rom(t: f64) -> f64 {
    let t = t.abs();
    if t < 1.0 {
        1.5 * t * t * t - 2.5 * t * t + 1.0
    } else if t < 2.0 {
        -0.5 * t * t * t + 2.5 * t * t - 4.0 * t + 2.0
    } else {
        0.0
    }
}

/// `frame` made `width` by `height`: by area where it shrinks (see
/// [`Taps`]), with `kernel` over 2 × `support` pixels where it grows.
pub(crate) fn resize_with(frame: &Frame, width: u32, height: u32, support: usize, kernel: fn(f64) -> f64) -> Frame {
    let (w, h) = (width as usize, height as usize);
    let (sw, sh) = (frame.width as usize, frame.height as usize);
    let mut out = Frame::new(width, height);
    if w == 0 || h == 0 || sw == 0 || sh == 0 {
        return out;
    }
    let rows = h.div_ceil(threads()).max(1);
    if w <= sw && h <= sh {
        let scaler = Scaler::new(frame, w, h);
        std::thread::scope(|scope| {
            for (part, band) in out.bgra.chunks_mut(w * 4 * rows).enumerate() {
                let scaler = &scaler;
                scope.spawn(move || {
                    let (mut sums, mut rgb) = (Vec::new(), vec![[0; 3]; w]);
                    for (i, row) in band.chunks_exact_mut(w * 4).enumerate() {
                        scaler.row(part * rows + i, &mut sums, &mut rgb);
                        for (o, [r, g, b]) in row.as_chunks_mut::<4>().0.iter_mut().zip(&rgb) {
                            *o = [*b as u8, *g as u8, *r as u8, 255];
                        }
                    }
                });
            }
        });
        return out;
    }
    let (xs, ys) = (Spread::new(sw, w, support, kernel), Spread::new(sh, h, support, kernel));
    std::thread::scope(|scope| {
        for (part, band) in out.bgra.chunks_mut(w * 4 * rows).enumerate() {
            let (xs, ys) = (&xs, &ys);
            scope.spawn(move || {
                let mut column = vec![[0i32; 3]; sw];
                for (i, row) in band.chunks_exact_mut(w * 4).enumerate() {
                    // Down the columns first, then across.
                    column.fill([0; 3]);
                    for (sy, wy) in ys.at(part * rows + i) {
                        let src = &frame.bgra[sy * sw * 4..(sy + 1) * sw * 4];
                        for (c, p) in column.iter_mut().zip(src.as_chunks::<4>().0) {
                            c[0] += i32::from(p[2]) * wy;
                            c[1] += i32::from(p[1]) * wy;
                            c[2] += i32::from(p[0]) * wy;
                        }
                    }
                    for (x, o) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let mut acc = [0i64; 3];
                        for (sx, wx) in xs.at(x) {
                            for (a, v) in acc.iter_mut().zip(column[sx]) {
                                *a += i64::from(v) * i64::from(wx);
                            }
                        }
                        let [r, g, b] = acc.map(|v| ((v + (1 << 23)) >> 24).clamp(0, 255) as u8);
                        *o = [b, g, r, 255];
                    }
                }
            });
        }
    });
    out
}

/// `frame` made `width` by `height`, as sharp as it can be: by area where
/// it shrinks, Catmull-Rom where it grows.
pub fn resize(frame: &Frame, width: u32, height: u32) -> Frame {
    resize_with(frame, width, height, 2, catmull_rom)
}

/// `frame` made as big as fits in `screen` keeping its shape, when it is
/// smaller: done here, with a sharp filter, rather than left to the
/// window, which would blur text it stretches. Bigger frames stay as they
/// are.
pub fn enlarge_to_fit(frame: Frame, screen: (u32, u32)) -> Frame {
    let (w, h) = enlarged_size(&frame, screen);
    if (w, h) == (frame.width, frame.height) { frame } else { resize(&frame, w, h) }
}

pub(crate) fn enlarged_size(frame: &Frame, screen: (u32, u32)) -> (u32, u32) {
    let (w, h) = (f64::from(frame.width), f64::from(frame.height));
    let scale = (f64::from(screen.0) / w).min(f64::from(screen.1) / h);
    let (fw, fh) = ((w * scale).round() as u32, (h * scale).round() as u32);
    if !scale.is_finite() || fw <= frame.width || fh <= frame.height {
        return (frame.width, frame.height);
    }
    (fw, fh)
}

// BT.709 in limited range, the usual for HD video, in 8.8 fixed point.
// Both ends convert with these, so colors come back as they were.
fn y_of([r, g, b]: [i32; 3]) -> u8 {
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8
}

fn uv_of([r, g, b]: [i32; 3]) -> (u8, u8) {
    ((((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128) as u8, (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8)
}

fn to_bgra(y: u8, u: u8, v: u8) -> [u8; 4] {
    let c = 298 * (i32::from(y) - 16);
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    [
        ((c + 541 * d + 128) >> 8).clamp(0, 255) as u8,
        ((c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8,
        ((c + 459 * e + 128) >> 8).clamp(0, 255) as u8,
        255,
    ]
}

/// Runs `each(first_pair, luma, chroma)` on bands of a `w` by `h` NV12
/// picture in `out`, one per thread; rows go in pairs, which share a row
/// of chroma.
fn in_bands(out: &mut [u8], w: usize, h: usize, each: impl Fn(usize, &mut [u8], &mut [u8]) + Sync) {
    let (luma, chroma) = out.split_at_mut(w * h);
    let pairs = (h / 2).div_ceil(threads()).max(1);
    std::thread::scope(|scope| {
        let parts = luma.chunks_mut(2 * w * pairs).zip(chroma.chunks_mut(w * pairs)).enumerate();
        for (part, (luma, chroma)) in parts {
            let each = &each;
            scope.spawn(move || each(part * pairs, luma, chroma));
        }
    });
}

/// Converts `frame` to NV12 at `width` by `height` (both even, no bigger
/// than the frame), each pixel the exact average of the area it covers: a
/// plane of Y, then one of interleaved U and V at half resolution. Split
/// between threads, as it is a big part of the time a picture takes.
pub fn bgra_to_nv12(frame: &Frame, width: u32, height: u32, out: &mut Vec<u8>) {
    let (w, h) = (width as usize, height as usize);
    out.resize(w * h * 3 / 2, 0);
    if w == 0 || h == 0 || frame.width == 0 || frame.height == 0 {
        return;
    }
    let scaler = Scaler::new(frame, w, h);
    in_bands(out, w, h, |first, luma, chroma| {
        let (mut sums, mut rgb) = (Vec::new(), vec![[0i32; 3]; 2 * w]);
        for (pair, (luma, uv)) in luma.chunks_mut(2 * w).zip(chroma.chunks_mut(w)).enumerate() {
            let y0 = (first + pair) * 2;
            let (top, bottom) = rgb.split_at_mut(w);
            scaler.row(y0, &mut sums, top);
            scaler.row(y0 + 1, &mut sums, bottom);
            for (l, p) in luma.iter_mut().zip(&rgb) {
                *l = y_of(*p);
            }
            for x in 0..w / 2 {
                let mut sum = [0i32; 3];
                for i in [2 * x, 2 * x + 1, w + 2 * x, w + 2 * x + 1] {
                    for c in 0..3 {
                        sum[c] += rgb[i][c];
                    }
                }
                (uv[x * 2], uv[x * 2 + 1]) = uv_of(sum.map(|v| (v + 2) / 4));
            }
        }
    });
}

/// Converts `frame` at `width` by `height` (both even) to two NV12
/// pictures that together keep every pixel's color, not one in four
/// (4:4:4, as the text on a screen needs): `main` is an ordinary picture,
/// with the color of the top-left pixel of each 2×2 square; `aux` holds
/// the rest. Its Y plane has, on each row, U then V of the odd columns;
/// its chroma plane U and V of the even columns on odd rows. Both encode
/// as video, at the same size.
pub fn bgra_to_nv12_pair(frame: &Frame, width: u32, height: u32, main: &mut Vec<u8>, aux: &mut Vec<u8>) {
    let (w, h) = (width as usize, height as usize);
    main.resize(w * h * 3 / 2, 0);
    aux.resize(w * h * 3 / 2, 0);
    if w == 0 || h == 0 || frame.width == 0 || frame.height == 0 {
        return;
    }
    let scaler = Scaler::new(frame, w, h);
    let (aux_luma, aux_chroma) = aux.split_at_mut(w * h);
    let pairs = (h / 2).div_ceil(threads()).max(1);
    let half = w / 2;
    let aux_parts = aux_luma.chunks_mut(2 * w * pairs).zip(aux_chroma.chunks_mut(w * pairs));
    let (main_luma, main_chroma) = main.split_at_mut(w * h);
    let main_parts = main_luma.chunks_mut(2 * w * pairs).zip(main_chroma.chunks_mut(w * pairs));
    std::thread::scope(|scope| {
        for (part, ((luma, uv), (aux_luma, aux_uv))) in main_parts.zip(aux_parts).enumerate() {
            let scaler = &scaler;
            scope.spawn(move || {
                let (mut sums, mut rgb) = (Vec::new(), vec![[0i32; 3]; w]);
                let rows = luma.chunks_mut(w).zip(aux_luma.chunks_mut(w)).enumerate();
                for (r, (luma, aux_luma)) in rows {
                    let y = part * pairs * 2 + r;
                    scaler.row(y, &mut sums, &mut rgb);
                    let (aux_u, aux_v) = aux_luma.split_at_mut(half);
                    let main_uv = &mut uv[(r / 2) * w..(r / 2 + 1) * w];
                    let odd_uv = &mut aux_uv[(r / 2) * w..(r / 2 + 1) * w];
                    for x in 0..half {
                        let (even, odd) = (rgb[2 * x], rgb[2 * x + 1]);
                        luma[2 * x] = y_of(even);
                        luma[2 * x + 1] = y_of(odd);
                        (aux_u[x], aux_v[x]) = uv_of(odd);
                        let (u, v) = uv_of(even);
                        let to = if y % 2 == 0 { &mut *main_uv } else { &mut *odd_uv };
                        (to[2 * x], to[2 * x + 1]) = (u, v);
                    }
                }
            });
        }
    });
}

/// Puts the two pictures [`bgra_to_nv12_pair`] made back together, from
/// decoded NV12: `pitch` bytes per row, chroma from row `chroma_row`.
pub fn nv12_pair_to_bgra(main: (&[u8], usize, usize), aux: (&[u8], usize, usize), width: u32, height: u32) -> Frame {
    let (w, h) = (width as usize, height as usize);
    let mut frame = Frame::new(width, height);
    if w == 0 || h == 0 {
        return frame;
    }
    let (main, mp, mrow) = main;
    let (aux, ap, arow) = aux;
    let rows = h.div_ceil(threads()).max(1);
    std::thread::scope(|scope| {
        for (part, out) in frame.bgra.chunks_mut(w * 4 * rows).enumerate() {
            scope.spawn(move || {
                for (i, out) in out.chunks_exact_mut(w * 4).enumerate() {
                    let y = part * rows + i;
                    let luma = &main[y * mp..y * mp + w];
                    let odd = &aux[y * ap..y * ap + w];
                    let even = if y % 2 == 0 { &main[(mrow + y / 2) * mp..] } else { &aux[(arow + y / 2) * ap..] };
                    for (x, o) in out.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                        let (left, right) = o.split_at_mut(4);
                        left.copy_from_slice(&to_bgra(luma[2 * x], even[2 * x], even[2 * x + 1]));
                        right.copy_from_slice(&to_bgra(luma[2 * x + 1], odd[x], odd[w / 2 + x]));
                    }
                }
            });
        }
    });
    frame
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
                        *o = to_bgra(luma[x], uv[x & !1], uv[x | 1]);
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
    encoders: Vec<VideoOptions>,
    /// The watchers' screens captures were asked to suit, and did: one at
    /// a time, as a monitor has one display mode.
    matched: Vec<(u32, u32)>,
    mode_held: bool,
    /// Sound playing on this "computer", not captured yet.
    sound: VecDeque<f32>,
    /// Sound captures open now.
    capturing: usize,
    /// Sound its speakers played, from other computers.
    heard: Vec<f32>,
    no_speakers: bool,
    /// Captures of the screen open now, and whether there can be only one.
    captures: usize,
    one_capture: bool,
    /// Whether it has the virtual display driver, the displays asked of it
    /// (width, height, Hz, own monitors), oldest first, and how many are
    /// held now.
    virtual_driver: bool,
    virtual_displays: Vec<(u32, u32, u32, OwnMonitors)>,
    virtual_held: usize,
    virtual_watched: bool,
    virtual_gone: bool,
    own_monitors: usize,
    /// The monitors captures were asked for, oldest first.
    captured: Vec<Option<usize>>,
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

    /// The options of every encoder made so far, oldest first.
    pub fn encoders(&self) -> Vec<VideoOptions> {
        self.lock().encoders.clone()
    }

    /// The watchers' screens captures were asked to suit, oldest first,
    /// but for the times another capture already suited one.
    pub fn matched(&self) -> Vec<(u32, u32)> {
        self.lock().matched.clone()
    }

    /// Input replayed on this "screen" so far.
    pub fn injected(&self) -> Vec<InputEvent> {
        self.lock().injected.clone()
    }

    /// Every viewer opened so far, oldest first.
    pub fn viewers(&self) -> Vec<Arc<MemoryViewer>> {
        self.lock().viewers.clone()
    }

    /// Plays `samples` on this "computer": the next sound captured.
    pub fn play_sound(&self, samples: &[f32]) {
        self.lock().sound.extend(samples);
    }

    /// Whether its sound is being captured now.
    pub fn capturing_sound(&self) -> bool {
        self.lock().capturing > 0
    }

    /// Lets the screen be captured only once at a time, as Windows does.
    pub fn capture_once(&self) {
        self.lock().one_capture = true;
    }

    /// Installs the virtual display driver on this "computer".
    pub fn install_virtual_display(&self) {
        self.lock().virtual_driver = true;
    }

    /// The virtual displays asked of it so far (width, height, Hz, own
    /// monitors), and how many are held now.
    pub fn virtual_displays(&self) -> (Vec<(u32, u32, u32, OwnMonitors)>, usize) {
        let st = self.lock();
        (st.virtual_displays.clone(), st.virtual_held)
    }

    /// Whether someone looks at its virtual display.
    pub fn virtual_display_watched(&self) -> bool {
        self.lock().virtual_watched
    }

    /// The monitor each capture was asked for so far, `None` for the main
    /// one.
    pub fn captured(&self) -> Vec<Option<usize>> {
        self.lock().captured.clone()
    }

    /// Someone sits down at this "computer", which takes the virtual
    /// display away.
    pub fn use_here(&self) {
        self.lock().virtual_gone = true;
    }

    /// How many streams asked for its own monitors.
    pub fn own_monitors_asked(&self) -> usize {
        self.lock().own_monitors
    }

    /// Plugs its speakers in, or pulls them out for the next to use them.
    pub fn plug_speakers(&self, there: bool) {
        self.lock().no_speakers = !there;
    }

    /// The sound its speakers played so far, from other computers.
    pub fn heard(&self) -> Vec<f32> {
        self.lock().heard.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryScreensState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Screens for MemoryScreens {
    fn capture(&self, monitor: Option<usize>) -> Result<Box<dyn Capture>> {
        let mut st = self.lock();
        st.captured.push(monitor);
        if st.one_capture && st.captures > 0 {
            return Err(PlatformError::Os("the screen is captured already".into()));
        }
        st.captures += 1;
        let showing = monitor.unwrap_or(0);
        Ok(Box::new(MemoryCapture { screens: self.clone(), seen: 0, frame: None, holds_mode: false, showing }))
    }

    fn encoder(&self, _width: u32, _height: u32, options: &VideoOptions) -> Result<Box<dyn Encoder>> {
        self.lock().encoders.push(*options);
        Ok(Box::new(RawCodec))
    }

    fn decoder(&self, _format: VideoFormat) -> Result<Box<dyn Decoder>> {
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
            shortcuts: Mutex::default(),
            sound: Mutex::default(),
            signal: Mutex::default(),
            pin: Mutex::default(),
        });
        self.lock().viewers.push(v.clone());
        Ok(v)
    }

    fn injector(&self) -> Result<Box<dyn InputInjector>> {
        Ok(Box::new(MemoryInjector(self.clone(), Held::default())))
    }

    fn virtual_display(&self, (width, height): (u32, u32), hz: u32, own: OwnMonitors) -> Result<Box<dyn HeldDisplay>> {
        let mut st = self.lock();
        if !st.virtual_driver {
            return Err(PlatformError::NotInstalled("The virtual display"));
        }
        st.virtual_displays.push((width, height, hz, own));
        st.virtual_held += 1;
        (st.virtual_watched, st.virtual_gone) = (true, false);
        Ok(Box::new(MemoryVirtualDisplay(self.clone())))
    }

    fn own_monitors(&self) -> bool {
        self.lock().own_monitors += 1;
        false
    }

    fn thumbnails(&self, most: (u32, u32)) -> Result<Vec<Frame>> {
        Ok(self.lock().screen.iter().map(|f| f.shrink_to_fit(most.0, most.1)).collect())
    }

    fn sound(&self) -> Result<Box<dyn SoundCapture>> {
        self.lock().capturing += 1;
        Ok(Box::new(MemorySoundCapture(self.clone())))
    }

    fn speakers(&self) -> Result<Box<dyn SoundPlayer>> {
        if self.lock().no_speakers {
            return Err(PlatformError::Os("no sound output".into()));
        }
        Ok(Box::new(MemorySpeakers(self.clone())))
    }
}

/// Captures what [`MemoryScreens::play_sound`] played.
struct MemorySoundCapture(MemoryScreens);

impl SoundCapture for MemorySoundCapture {
    fn read(&mut self, out: &mut Vec<f32>, timeout: Duration) -> Result<()> {
        let mut st = self.0.lock();
        if st.sound.is_empty() {
            drop(st);
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            return Ok(());
        }
        out.extend(st.sound.drain(..));
        Ok(())
    }
}

impl Drop for MemorySoundCapture {
    fn drop(&mut self) {
        self.0.lock().capturing -= 1;
    }
}

/// Keeps what it plays, at once, for [`MemoryScreens::heard`].
struct MemorySpeakers(MemoryScreens);

impl SoundPlayer for MemorySpeakers {
    fn play(&mut self, samples: &[f32]) {
        self.0.lock().heard.extend_from_slice(samples);
    }

    fn clear(&mut self) {}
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

    fn shortcuts(&self) -> Vec<Shortcut> {
        vec![Shortcut::Lock]
    }
}

impl Drop for MemoryInjector {
    fn drop(&mut self) {
        let released = self.1.release_all();
        self.0.lock().injected.extend(released);
    }
}

struct MemoryVirtualDisplay(MemoryScreens);

impl HeldDisplay for MemoryVirtualDisplay {
    /// Right of its only other monitor.
    fn monitor(&self) -> Option<usize> {
        Some(1)
    }

    fn watched(&self, yes: bool) {
        self.0.lock().virtual_watched = yes;
    }

    fn gone(&self) -> bool {
        self.0.lock().virtual_gone
    }
}

impl Drop for MemoryVirtualDisplay {
    fn drop(&mut self) {
        self.0.lock().virtual_held -= 1;
    }
}

struct MemoryCapture {
    screens: MemoryScreens,
    seen: u64,
    frame: Option<Frame>,
    holds_mode: bool,
    showing: usize,
}

impl Drop for MemoryCapture {
    fn drop(&mut self) {
        let mut st = self.screens.lock();
        st.captures -= 1;
        if self.holds_mode {
            st.mode_held = false;
        }
    }
}

impl Capture for MemoryCapture {
    fn showing(&self) -> usize {
        self.showing
    }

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

    fn match_screen(&mut self, screen: (u32, u32)) {
        let mut st = self.screens.lock();
        if !st.mode_held {
            st.mode_held = true;
            st.matched.push(screen);
            drop(st);
            self.holds_mode = true;
        }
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
    shortcuts: Mutex<Vec<Shortcut>>,
    /// The sound button as it shows, and where it sends the choice.
    sound: Mutex<(Option<bool>, Option<SoundSink>)>,
    signal: Mutex<Option<Signal>>,
    /// Whether the connection's numbers stay on the screen, and where the
    /// choice goes.
    pin: Mutex<(bool, Option<PinSink>)>,
}

impl MemoryViewer {
    pub fn frame(&self) -> Option<Frame> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0.clone()
    }

    pub fn pointer_shape(&self) -> Option<PointerShape> {
        *self.pointer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The shortcuts offered now.
    pub fn offered_shortcuts(&self) -> Vec<Shortcut> {
        self.shortcuts.lock().unwrap_or_else(|e| e.into_inner()).clone()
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

    /// How the connection shows as doing, while streaming.
    pub fn signal_shown(&self) -> Option<Signal> {
        self.signal.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The sound button: `None` while hidden, else whether sound plays.
    pub fn sound_shown(&self) -> Option<bool> {
        self.sound.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    /// Plays the person pressing the sound button to hear (`true`) or mute
    /// the other computer: true if the window had somewhere to tell.
    pub fn choose_sound(&self, on: bool) -> bool {
        let choose = self.sound.lock().unwrap_or_else(|e| e.into_inner()).1.clone();
        choose.map(|choose| choose(on)).is_some()
    }

    /// Whether the connection's numbers stay on the screen.
    pub fn signal_pinned(&self) -> bool {
        self.pin.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    /// Plays the person pressing the button that keeps the connection's
    /// numbers on the screen (`true`) or not: true if the window had
    /// somewhere to tell.
    pub fn choose_pin(&self, pinned: bool) -> bool {
        let choose = {
            let mut pin = self.pin.lock().unwrap_or_else(|e| e.into_inner());
            pin.0 = pinned;
            pin.1.clone()
        };
        choose.map(|choose| choose(pinned)).is_some()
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

    fn shortcuts(&self, offered: &[Shortcut]) {
        *self.shortcuts.lock().unwrap_or_else(|e| e.into_inner()) = offered.to_vec();
    }

    fn sound(&self, playing: Option<bool>) {
        self.sound.lock().unwrap_or_else(|e| e.into_inner()).0 = playing;
    }

    fn set_sound(&self, choose: Option<SoundSink>) {
        self.sound.lock().unwrap_or_else(|e| e.into_inner()).1 = choose;
    }

    fn signal(&self, signal: Option<Signal>) {
        *self.signal.lock().unwrap_or_else(|e| e.into_inner()) = signal;
    }

    fn pin_signal(&self, pinned: bool) {
        self.pin.lock().unwrap_or_else(|e| e.into_inner()).0 = pinned;
    }

    fn set_pin_signal(&self, choose: Option<PinSink>) {
        self.pin.lock().unwrap_or_else(|e| e.into_inner()).1 = choose;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_against_an_edge_goes_on_to_the_monitor_there() {
        // Three side by side, the middle one main and taller:
        // [ 0: 1920x1080 at -1920,180 ][ 1: 2560x1440 ][ 2: 1920x1080 at 2560,0 ]
        let m = |w, h, x, y| Monitor { width: w, height: h, primary: (x, y) == (0, 0), place: Some((x, y)) };
        let all = [m(1920, 1080, -1920, 180), m(2560, 1440, 0, 0), m(1920, 1080, 2560, 0)];
        // Shown at 1280x720 (half size); against the right edge halfway
        // down, row 720 of monitor 1: row 720 of monitor 2, just in from
        // its left edge.
        let (to, (x, y)) = crossing(&all, 1, (1279, 360), (1280, 720)).unwrap();
        assert_eq!(to, 2);
        assert!((x - LANDING_IN).abs() < 1e-9);
        assert!((y - 720.5 / 1080.0).abs() < 1e-3, "{y}");
        // Past the edge (the pointer outside the picture) counts too.
        assert_eq!(crossing(&all, 1, (1400, 360), (1280, 720)).map(|c| c.0), Some(2));
        // To the left, at row 720 of monitor 0's 180..1260: its row 540.
        let (to, (x, y)) = crossing(&all, 1, (0, 360), (1280, 720)).unwrap();
        assert_eq!(to, 0);
        assert!((x - (1.0 - LANDING_IN)).abs() < 1e-9);
        assert!((y - 540.5 / 1080.0).abs() < 1e-3, "{y}");
        // Left of the top of monitor 1, monitor 0 isn't there: nowhere.
        assert_eq!(crossing(&all, 1, (0, 40), (1280, 720)), None);
        // Away from the edges, above or below them: nowhere.
        assert_eq!(crossing(&all, 1, (640, 360), (1280, 720)), None);
        assert_eq!(crossing(&all, 1, (640, 0), (1280, 720)), None);
        assert_eq!(crossing(&all, 1, (640, 719), (1280, 720)), None);
        // And back from monitor 2.
        assert_eq!(crossing(&all, 2, (0, 500), (1920, 1080)).map(|c| c.0), Some(1));
        // Without places (an older computer): nowhere.
        let unknown = all.map(|m| Monitor { place: None, ..m });
        assert_eq!(crossing(&unknown, 1, (1279, 360), (1280, 720)), None);
    }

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
        // second covers half a black column and a white one, and comes
        // out two thirds white.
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
        assert!((155..185).contains(&grey(1)), "{:?}", &back.bgra[..16]);
    }

    #[test]
    fn a_smaller_picture_is_enlarged_to_fit_the_screen() {
        // Columns alternating dark and light, half again as big: the
        // shape kept, nothing beyond the two colors' range, both still
        // there (no blur to a flat grey).
        let mut frame = Frame::filled(64, 36, [40, 40, 40, 255]);
        for p in frame.bgra.as_chunks_mut::<4>().0.iter_mut().skip(1).step_by(2) {
            *p = [200, 200, 200, 255];
        }
        let big = enlarge_to_fit(frame.clone(), (96, 60));
        assert_eq!((big.width, big.height), (96, 54));
        let row: Vec<u8> = big.bgra[..96 * 4].chunks(4).map(|p| p[1]).collect();
        assert!(row.iter().all(|&v| (20..=220).contains(&v)), "{row:?}");
        assert!(row.iter().any(|&v| v < 60) && row.iter().any(|&v| v > 180), "{row:?}");

        // A flat picture stays flat; one as big as the screen stays.
        let flat = enlarge_to_fit(Frame::filled(10, 10, [9, 99, 199, 255]), (30, 40));
        assert_eq!(flat, Frame::filled(30, 30, [9, 99, 199, 255]));
        assert_eq!(enlarge_to_fit(frame.clone(), (64, 36)), frame);
        assert_eq!(enlarge_to_fit(frame.clone(), (32, 18)), frame);
    }

    #[test]
    fn halving_averages_each_square_of_four() {
        // Columns alternating black and white, halved: every pixel is the
        // mean of a black and a white one, with no column left over.
        let mut frame = Frame::filled(8, 4, [0, 0, 0, 255]);
        for y in 0..4 {
            for x in (1..8).step_by(2) {
                frame.bgra[(y * 8 + x) * 4..(y * 8 + x) * 4 + 3].fill(255);
            }
        }
        let mut nv12 = Vec::new();
        bgra_to_nv12(&frame, 4, 2, &mut nv12);
        let back = nv12_to_bgra(&nv12, 4, 2, 4, 2);
        for px in back.bgra.chunks(4) {
            assert!((120..136).contains(&px[1]), "{:?}", back.bgra);
        }
    }

    /// Pixels side by side of very different colors, which color at half
    /// resolution can't keep apart.
    fn confetti(width: u32, height: u32) -> Frame {
        let mut frame = Frame::new(width, height);
        const COLORS: [[u8; 4]; 4] = [[255, 0, 0, 255], [0, 0, 255, 255], [0, 200, 0, 255], [40, 220, 250, 255]];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let c = COLORS[(x * 7 + y * 3 + x / 3) % 4];
                frame.bgra[(y * width as usize + x) * 4..][..4].copy_from_slice(&c);
            }
        }
        frame
    }

    fn mean_difference(a: &Frame, b: &Frame) -> f64 {
        let sum: u64 = a.bgra.iter().zip(&b.bgra).map(|(x, y)| u64::from(x.abs_diff(*y))).sum();
        sum as f64 / a.bgra.len() as f64
    }

    #[test]
    fn two_pictures_carry_every_pixels_own_color() {
        let (w, h) = (32, 18);
        let frame = confetti(w, h);
        let (mut main, mut aux) = (Vec::new(), Vec::new());
        bgra_to_nv12_pair(&frame, w, h, &mut main, &mut aux);
        let pitch = w as usize;
        let rows = h as usize;
        let back = nv12_pair_to_bgra((&main, pitch, rows), (&aux, pitch, rows), w, h);
        let full = mean_difference(&frame, &back);
        assert!(full < 2.0, "4:4:4 differs by {full:.1}");

        let mut nv12 = Vec::new();
        bgra_to_nv12(&frame, w, h, &mut nv12);
        let half = mean_difference(&frame, &nv12_to_bgra(&nv12, pitch, rows, w, h));
        assert!(half > full * 5.0, "4:2:0 differs by {half:.1}, 4:4:4 by {full:.1}");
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
