//! Screen sharing. A virtual desktop tied to a paired computer holds a
//! full-screen window showing that computer's screen; while the desktop is
//! showing (and a little after, so switching back is instant) the window
//! streams video from it over a connection of its own.

mod adaptive;
mod audio;
#[cfg(all(test, windows))]
mod loopback;
#[cfg(all(test, windows))]
mod motion_start;
mod policy;
#[cfg(all(test, windows))]
mod simulation;
mod timing;
mod trace;

use adaptive::Flow;
use otherdesk_platform::scroll;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use otherdesk_platform::{
    Capture, Decoder, DesktopId, Desktops, Encoder, Frame, InputEvent, InputInjector, Monitor, PlatformError,
    PointerShape, Rate, SOUND_FRAME, ScreenArea, Screens, Signal, SoundCapture, SoundDecoder, SoundEncoder,
    SoundPlayer, VideoCodec, VideoFormat, VideoFrame, VideoOptions, Viewer, video_size,
};
use otherdesk_proto::{
    Acceleration, Adaptive, Engine, Fallback, FrameFeedback, Message, PROTOCOL_VERSION, SCREEN_PORT, ScreenUpdate,
    StreamQuality, StreamReport, StreamTuning, read_message, read_update, write_message, write_update,
};

use crate::identity::DeviceId;
use crate::internet::Target;
use crate::node::{
    CONNECT_TIMEOUT, DesktopView, HANDSHAKE_TIMEOUT, IDLE_TIMEOUT, Inner, Phase, Route, WAKING_FOR, spawn,
};
use crate::quality::{Latency, Samples, StreamMeter, Streaming, megabits, millis};
use crate::secure::{self, Channel, SecureWriter};
use crate::settings::StreamSettings;

/// How long a desktop's stream keeps going after switching away from it.
const LINGER: Duration = Duration::from_secs(30);
/// How often to look for new desktops, bindings and connections, besides
/// waking up whenever another desktop shows.
const CHECK_EVERY: Duration = Duration::from_millis(250);
/// Wait before trying again after a stream failed.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How long to wait for the screen host to answer: on the local network
/// it does at once, if it is there.
const HOST_TIMEOUT: Duration = Duration::from_millis(1200);
/// How often a computer not connected is sent Wake-on-LAN packets while
/// its desktop shows.
const WAKE_EVERY: Duration = Duration::from_secs(60);
/// A quiet screen still sends something this often.
const IDLE_EVERY: Duration = Duration::from_secs(2);
/// A still picture is encoded again this many times after it stops
/// changing, finer each time, so it sharpens.
const REFINE: u32 = 3;
/// A network too slow to take a picture for this long ends the stream.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Pictures sent and not yet answered with `Shown`, at most: more would
/// wait in the network, and show late. A screen that changes faster than
/// they are shown skips the pictures in between instead. The watcher
/// picks how many, from 1 to this.
const MOST_IN_FLIGHT: u8 = 3;
/// While the watcher moved the pointer this recently and the real one
/// doesn't follow, it keeps a pointer of its own showing: it must never
/// be left without one.
const MOVING: Duration = Duration::from_millis(600);
/// How many of the watcher's latest pointer positions count as its own.
const POINTER_TRAIL: usize = 8;
/// The longest the watcher's input waits for another monitor to show.
const MONITOR_WAIT: Duration = Duration::from_secs(1);
/// How often thumbnails of the monitors are taken while the watcher asks.
const THUMBNAIL_EVERY: Duration = Duration::from_millis(350);
/// Pings waiting for an answer, at most: a watcher sends one a second.
const PINGS: usize = 16;
/// The biggest thumbnail a watcher may ask for, and accept.
const THUMBNAIL_MOST: (u32, u32) = (640, 400);
/// How often the host looks whether the watcher may still see its screen.
/// Refused twice in a row ends the stream: once could be a file read just
/// as it was being replaced.
const ACCESS_EVERY: Duration = Duration::from_millis(250);
/// How long a stream cut off has to let go of the keys it holds by itself.
const LET_GO: Duration = Duration::from_millis(500);
/// How long a window's next stream waits for the one before to end.
const END_WAIT: Duration = Duration::from_secs(2);
/// How often the host looks whether its sound is still shared.
const SOUND_CHECK_EVERY: Duration = Duration::from_millis(500);
/// Wait after the sound couldn't be captured before trying again.
const SOUND_RETRY_AFTER: Duration = Duration::from_secs(5);
/// 10 ms of sound quieter than this throughout is silence, not sent: the
/// watcher hears nothing then anyway, and each sound after it starts in
/// step with the picture.
const SILENCE: f32 = 1e-4;

/// What a watcher asked for.
pub(crate) struct Request {
    /// Its screen's size: bigger pictures are made this small.
    pub most: (u32, u32),
    pub quality: StreamQuality,
    pub in_flight: u8,
    /// The codecs it can decode, the one it prefers first.
    pub codecs: Vec<VideoCodec>,
    /// Switch the monitor to the display mode that suits `most` best.
    pub match_screen: bool,
    /// Whether it wants this computer's sound now; `None` from a watcher
    /// that knows nothing of sound, which is never sent any.
    pub sound: Option<bool>,
    /// It can read where the monitors are ([`Monitor::place`]).
    pub places: bool,
    pub adaptive: Option<Adaptive>,
    pub tuning: Option<StreamTuning>,
}

/// How a quality is made: the video settings to try, best first (the
/// next if this computer can't make one), and the most pictures a second.
fn video_for(quality: StreamQuality, codecs: &[VideoCodec]) -> (Vec<VideoOptions>, u32) {
    let mut options = Vec::new();
    if quality == StreamQuality::Lossless && codecs.contains(&VideoCodec::Lossless) {
        // Every pixel exactly: about 280 Mbit/s while a 1920×1200 screen
        // of text scrolls, a few KB a word typed. Where the watcher can't
        // decode it, as sharp as video gets.
        options.push(VideoOptions {
            format: VideoFormat { codec: VideoCodec::Lossless, full_chroma: true },
            ..VideoOptions::default()
        });
    }
    // Every pixel's own color: text drawn with ClearType has colored
    // edges a pixel wide, which half-resolution color (4:2:0) smears.
    // Measured on a 2880×1800 screen of text sent at 1728×1080, 4:2:0
    // can't get closer than 33.5 dB to the exact picture before any
    // compression, 4:4:4 at a quantizer of 30 already gets 35 dB while
    // moving, at less data than 4:2:0 needs for 33 dB.
    let (qp, still_qp, fps) = match quality {
        // About 50 Mbit/s while text scrolls; a still screen within
        // 51 dB of the original, which looks the same.
        StreamQuality::Max | StreamQuality::Lossless => (18, 4, 60),
        StreamQuality::Balanced => (24, 10, 60),
        StreamQuality::Saver => (30, 16, 30),
    };
    let mut codecs: Vec<VideoCodec> = codecs.iter().copied().filter(|&c| c != VideoCodec::Lossless).collect();
    if !codecs.contains(&VideoCodec::H264) {
        codecs.push(VideoCodec::H264);
    }
    for full_chroma in [true, false] {
        for &codec in &codecs {
            options.push(VideoOptions {
                format: VideoFormat { codec, full_chroma },
                rate: Rate::Quality { qp },
                still_qp,
            });
        }
    }
    // Last, what every encoder does.
    options.push(VideoOptions::default());
    (options, fps)
}

/// What the thread reading the watcher's messages tells the one sending
/// pictures.
#[derive(Default)]
struct FromWatcher {
    keyframe: AtomicBool,
    done: AtomicBool,
    flow: Mutex<Flow>,
    wake: timing::Wake,
    feedback: Mutex<policy::Credits>,
    injection: Mutex<Samples>,
    no_scroll: AtomicBool,
    input_at: Mutex<Option<Instant>>,
    /// Where the watcher put the pointer lately, latest last.
    pointer: Mutex<VecDeque<(u16, u16)>>,
    /// When the watcher last moved the pointer.
    moved_at: Mutex<Option<Instant>>,
    /// When Windows last refused the watcher's input (a program running
    /// as administrator in front, say).
    refused_at: Mutex<Option<Instant>>,
    /// The monitor the watcher asked to see, until the stream takes it,
    /// and whether it is still switching to it: input waits meanwhile, so
    /// what the watcher sends after asking (a drag carried over) lands
    /// on the monitor it asked for.
    monitor: Mutex<(Option<usize>, bool)>,
    switched: Condvar,
    /// Where the monitor showing is, for the pointer to land on it.
    area: Mutex<Option<ScreenArea>>,
    /// The size of thumbnails the watcher asks for, while it does.
    thumbnails: Mutex<Option<(u32, u32)>>,
    /// Thumbnails taken (monitor, PNG), waiting to be sent.
    thumbnails_ready: Mutex<Vec<(u8, Vec<u8>)>>,
    /// The watcher wants this computer's sound.
    sound: AtomicBool,
    /// Replays the watcher's input, until it may send no more. What it
    /// still held down is let go of as this goes.
    injector: Mutex<Option<Box<dyn InputInjector>>>,
    /// The streams that were here before this one are gone, and with them
    /// the display mode they may have held.
    rematch: AtomicBool,
}

impl FromWatcher {
    fn credits(&self) -> std::sync::MutexGuard<'_, policy::Credits> {
        self.feedback.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sent(&self, start: Instant, bytes: usize, frame: Submission, engine: Option<Engine>) {
        self.credits().sent(frame, engine);
        self.flow().sent(start, bytes, frame.motion, frame.cost);
    }

    fn new_generation(&self, policy: &mut policy::Policy) {
        policy.reset_samples();
        self.credits().restart();
        let mut flow = self.flow();
        flow.set_fps(policy.effective());
        flow.new_encoder();
    }

    fn flow(&self) -> std::sync::MutexGuard<'_, Flow> {
        self.flow.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn injector(&self) -> std::sync::MutexGuard<'_, Option<Box<dyn InputInjector>>> {
        self.injector.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// No more pictures, sound or input: each thread of the stream ends at
    /// its next step.
    fn end(&self) {
        self.done.store(true, Ordering::SeqCst);
        self.wake.notify_one();
        self.switched.notify_all();
    }

    /// Waits, a while at most, until the monitor the watcher asked for
    /// shows (or can't).
    fn wait_for_monitor(&self) {
        let asked = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .switched
            .wait_timeout_while(asked, MONITOR_WAIT, |(_, switching)| *switching && !self.done.load(Ordering::SeqCst));
    }

    /// The monitor asked for shows now, unless another was asked for
    /// since.
    fn monitor_switched(&self) {
        let mut asked = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        if asked.0.is_none() {
            asked.1 = false;
            self.switched.notify_all();
        }
    }
}

/// The connection to the watcher, which the pictures and the sound share,
/// each update whole.
struct ToWatcher(Mutex<SecureWriter>);

impl ToWatcher {
    fn put(&self, update: &ScreenUpdate) -> std::result::Result<(), otherdesk_proto::ProtoError> {
        write_update(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()), update)
    }
}

/// Sends our screen to a paired computer, on the connection it opened for
/// it, until it closes it.
pub(crate) fn serve(inner: &Arc<Inner>, remote: DeviceId, mut ch: Channel, request: Request) {
    let refuse = |mut ch: Channel, why: &str| {
        let _ = write_message(&mut ch.writer, &Message::ScreenError(why.to_owned()));
        ch.writer.shutdown();
    };
    let Some(name) = inner.state().paired.get(&remote).map(|p| p.name.clone()) else {
        return refuse(ch, "this computer isn't paired");
    };
    if !inner.settings().share_screen {
        return refuse(ch, "that computer doesn't share its screen");
    }
    let Some(screens) = inner.screens.clone() else {
        return refuse(ch, "that computer can't share its screen");
    };
    let capture = match screens.capture(None) {
        Ok(c) => c,
        Err(e) => return refuse(ch, &e.to_string()),
    };
    let serial = inner.next_serial.fetch_add(1, Ordering::SeqCst);
    let (link, audio) = mpsc::sync_channel(1);
    let ready = if request.adaptive.is_some() {
        if request.sound.is_some() {
            inner.state().audio_links.insert((remote, serial), link);
        }
        Message::ScreenReady(serial)
    } else {
        Message::ScreenStart
    };
    let auto = if request.quality == StreamQuality::Max { request.adaptive.unwrap_or_default() } else { Adaptive::Off };
    let fps = policy::ceiling(&request, capture.refresh_hz()).0.min(60);
    let flow = Mutex::new(Flow::new(auto, request.in_flight, fps).keep_rate(policy::fixed(&request)));
    if write_message(&mut ch.writer, &ready).is_err() {
        inner.state().audio_links.remove(&(remote, serial));
        return;
    }
    inner.state().watchers.push((serial, name));
    inner.changed();

    // The watching side sends its mouse and keyboard and asks for
    // keyframes; it ends the stream by closing the connection. Whatever it
    // still held down is let go of then, when the injector goes.
    let from = Arc::new(FromWatcher {
        keyframe: AtomicBool::new(true),
        flow,
        sound: AtomicBool::new(request.sound == Some(true)),
        ..Default::default()
    });
    *from.area.lock().unwrap_or_else(|e| e.into_inner()) = capture.area();
    let injector = screens.injector().ok();
    let shortcuts = injector.as_ref().map(|i| i.shortcuts()).unwrap_or_default();
    *from.injector() = injector;
    // Started the first time the watcher asks; ends with the stream.
    let mut thumbnailer = false;
    let thumbnail_screens = screens.clone();
    let mut reader = ch.reader;
    let _ = reader.tcp().set_read_timeout(None);
    let _ = reader.tcp().set_write_timeout(Some(WRITE_TIMEOUT));
    let out = Arc::new(ToWatcher(Mutex::new(ch.writer)));
    {
        let (inner, from, socket) = (inner.clone(), from.clone(), reader.tcp().try_clone().ok());
        let match_screen = request.match_screen;
        spawn("otherdesk-screen-access", move || guard(&inner, remote, serial, &from, socket, match_screen));
    }
    // Answers go out behind whatever is being sent: that delay counts. A
    // thread of their own waits for it, so input and acknowledgements
    // never do.
    let (ping, pings) = mpsc::sync_channel(PINGS);
    {
        let out = out.clone();
        spawn("otherdesk-screen-pong", move || {
            for () in pings {
                if out.put(&ScreenUpdate::Pong).is_err() {
                    break;
                }
            }
        });
    }
    {
        let from = from.clone();
        spawn("otherdesk-screen-in", move || {
            let mut area = None;
            while let Ok(msg) = read_message(&mut reader) {
                // Ended here, whatever the watcher still sends.
                if from.done.load(Ordering::SeqCst) {
                    break;
                }
                match msg {
                    Message::Keyframe => {
                        // Avoid using a potentially buffered frame as a reference.
                        from.no_scroll.store(true, Ordering::SeqCst);
                        from.keyframe.store(true, Ordering::SeqCst);
                    }
                    Message::ShowMonitor(i) => {
                        *from.monitor.lock().unwrap_or_else(|e| e.into_inner()) = (Some(usize::from(i)), true);
                        from.wake.notify_one();
                    }
                    Message::Thumbnails(size) => {
                        let size = size.map(|(w, h)| {
                            (u32::from(w).clamp(16, THUMBNAIL_MOST.0), u32::from(h).clamp(16, THUMBNAIL_MOST.1))
                        });
                        *from.thumbnails.lock().unwrap_or_else(|e| e.into_inner()) = size;
                        if size.is_some() && !thumbnailer {
                            let (from, screens) = (from.clone(), thumbnail_screens.clone());
                            spawn("otherdesk-thumbnails", move || take_thumbnails(&*screens, &from));
                            thumbnailer = true;
                        }
                    }
                    Message::Shown => {
                        from.credits().ack(Duration::ZERO, None);
                        from.flow().ack(Instant::now(), Duration::ZERO, false);
                        from.wake.notify_one();
                    }
                    Message::FrameDone { decode_us, busy, feedback } => {
                        let decode = Duration::from_micros(decode_us.into());
                        from.credits().ack(decode, feedback);
                        from.flow().ack(Instant::now(), decode, busy);
                        from.wake.notify_one();
                    }
                    Message::Visible(visible) => {
                        from.flow().visible(visible, Instant::now());
                        from.wake.notify_one();
                    }
                    Message::Ping => {
                        let _ = ping.try_send(());
                    }
                    Message::Sound(on) => from.sound.store(on, Ordering::SeqCst),
                    Message::Input(event) => {
                        if !matches!(event, InputEvent::MouseTo { .. }) {
                            *from.input_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                        }
                        from.wait_for_monitor();
                        if let InputEvent::MouseTo { x, y } = event {
                            let mut trail = from.pointer.lock().unwrap_or_else(|e| e.into_inner());
                            if trail.len() == POINTER_TRAIL {
                                trail.pop_front();
                            }
                            trail.push_back((x, y));
                            *from.moved_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                        }
                        if let Some(injector) = from.injector().as_mut().filter(|_| !from.done.load(Ordering::SeqCst)) {
                            let now = *from.area.lock().unwrap_or_else(|e| e.into_inner());
                            if area != Some(now) {
                                injector.set_area(now);
                                area = Some(now);
                            }
                            // Refused now and then (a UAC prompt in front):
                            // the next event tries again.
                            let start = Instant::now();
                            if injector.inject(&event).is_err() {
                                *from.refused_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                            } else {
                                from.injection.lock().unwrap_or_else(|e| e.into_inner()).add(start.elapsed());
                            }
                        }
                    }
                    _ => {}
                }
            }
            drop(from.injector().take());
            from.end();
        });
    }
    if out.put(&ScreenUpdate::Shortcuts(shortcuts)).is_ok() {
        // Only a watcher that knows of sound is offered it.
        if request.sound.is_some() {
            let (inner, screens, out, from) = (inner.clone(), screens.clone(), out.clone(), from.clone());
            spawn("otherdesk-sound", move || send_sound(&inner, &*screens, &out, &from, audio));
        }
        let _ = stream(&*screens, capture, &out, &from, &request);
    }
    from.end();
    out.0.lock().unwrap_or_else(|e| e.into_inner()).shutdown();

    inner.state().audio_links.remove(&(remote, serial));
    inner.state().watchers.retain(|(s, _)| *s != serial);
    inner.changed();
}

/// Ends a live stream once `remote` may no longer see this screen: it was
/// unpaired, or the screen is no longer shared. Also tells it when the
/// streams that were here before it are gone.
fn guard(
    inner: &Inner,
    remote: DeviceId,
    serial: u64,
    from: &FromWatcher,
    socket: Option<TcpStream>,
    match_screen: bool,
) {
    let before = || inner.state().watchers.iter().any(|(s, _)| *s < serial);
    let mut overlaps = match_screen && before();
    let mut refused = 0;
    while refused < 2 {
        std::thread::sleep(ACCESS_EVERY);
        if from.done.load(Ordering::SeqCst) {
            break;
        }
        if overlaps && !before() {
            overlaps = false;
            from.rematch.store(true, Ordering::SeqCst);
            from.wake.notify_one();
        }
        // The person's Otherdesk, another process, changes the files. One
        // that can't be read leaves what was known.
        if inner.screen_host {
            inner.reload();
        }
        let allowed = inner.state().paired.contains(&remote) && inner.settings().share_screen;
        refused = if allowed { 0 } else { refused + 1 };
    }
    from.end();
    // Not through the writer: it may be in the middle of a picture.
    if let Some(socket) = socket {
        let _ = socket.shutdown(Shutdown::Both);
    }
    // The thread replaying input is best placed to let go of what is held:
    // it is on the desktop Windows shows. But closing the connection
    // doesn't always wake it.
    let ended = Instant::now();
    while ended.elapsed() < LET_GO && from.injector().is_some() {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(from.injector().take());
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Submission {
    key: bool,
    motion: bool,
    cost: Duration,
    /// Encoder work and waits that exclusively block the next input.
    local: Duration,
    /// Path-dependent preparation, excluding source acquisition and Scroll.
    prepare: Duration,
    /// The capture already composed the CPU picture during acquisition.
    unmeasured_readback: bool,
}

/// Unsent encoder inputs and their optional scroll reference. Sent packets
/// belong exclusively to Flow, including across encoder restarts.
#[derive(Default)]
struct References {
    inputs: VecDeque<Submission>,
    pending: bool,
    previous: Option<Frame>,
}

impl References {
    /// `scrolls`: the picture is one that scroll copies work on.
    /// `reference`: a copy of it is worth keeping for the next one, as the
    /// watcher may use them too.
    fn submitted(
        &mut self,
        input: Submission,
        restarted: bool,
        buffered: bool,
        scrolls: bool,
        reference: Option<&Frame>,
    ) {
        if restarted {
            *self = Self::default();
            self.inputs.push_back(Submission { key: true, motion: false, ..input });
            return;
        }
        self.inputs.push_back(input);
        self.pending = buffered && scrolls;
        if let Some(frame) = reference {
            if let Some(old) = &mut self.previous
                && (old.width, old.height) == (frame.width, frame.height)
            {
                old.bgra.copy_from_slice(&frame.bgra);
            } else {
                self.previous = Some(frame.clone());
            }
        } else {
            self.previous = None;
        }
    }
}

fn stream(
    screens: &dyn Screens,
    mut capture: Box<dyn Capture>,
    out: &ToWatcher,
    from: &FromWatcher,
    request: &Request,
) -> crate::Result<()> {
    let gpu = request.tuning.is_some_and(|t| t.acceleration == Acceleration::Auto)
        && request.quality != StreamQuality::Lossless;
    let direct = |e: &dyn Encoder| gpu && e.accepts_texture() && !e.format().full_chroma;
    // How many more times a picture that stops changing goes out. Lossless
    // is exact the first time, and makes nothing of the same picture again.
    let passes = |e: Option<&dyn Encoder>| {
        if e.is_some_and(|e| e.format().codec == VideoCodec::Lossless) { 0 } else { from.flow().passes() }
    };
    let mut times = timing::SenderTimes::default();
    let mut pace = timing::Pacer::new(Instant::now());
    let mut last_encoded = Instant::now() - Duration::from_secs(1);
    let mut applied_qp = None;
    let mut can_set_qp = true;
    let mut refs = References::default();
    // After a scroll, sharpen with small lossless strips until all rows
    // are exact. A new change can interrupt after any strip.
    let mut exact_rows: Option<usize> = None;
    let mut encoder: Option<Box<dyn Encoder>> = None;
    // A simultaneous resize invalidates even a pending backend retry.
    let mut encoder_size = None;
    let mut refine = 0;
    // The encoder is sharpening a still picture.
    let mut sharpening = false;
    let mut told: Option<String> = None;
    let mut last_sent = Instant::now();
    let mut pointer_told = None;
    // The picture changed since it was last sent.
    let mut dirty = false;
    let mut trail = Vec::with_capacity(POINTER_TRAIL);
    let mut monitors_told = None;
    if request.match_screen {
        capture.match_screen(request.most);
    }
    let mut source_hz = capture.refresh_hz();
    let mut policy = policy::Policy::new(request, source_hz);
    from.flow().set_fps(policy.effective());
    // At a fixed rate the still picture goes out again in every slot, so
    // the encoder, link and viewer never slow down and motion starts at
    // full rate. Only real work (not a repeat) restarts the refinement wait.
    let fixed = policy::fixed(request);
    let mut last_work = last_encoded;
    while !from.done.load(Ordering::SeqCst) {
        if last_sent.elapsed() >= IDLE_EVERY {
            out.put(&ScreenUpdate::Idle)?;
            last_sent = Instant::now();
        }
        if request.tuning.is_some()
            && let Some(enc) = &encoder
        {
            times.report(from, out, &policy, enc.engine())?;
        }
        let thumbnails = std::mem::take(&mut *from.thumbnails_ready.lock().unwrap_or_else(|e| e.into_inner()));
        for (monitor, png) in thumbnails {
            out.put(&ScreenUpdate::Thumbnail { monitor, png })?;
        }
        let asked = from.monitor.lock().unwrap_or_else(|e| e.into_inner()).0.take();
        if let Some(i) = asked {
            if i != capture.showing()
                // Kept on the one showing if the other can't be captured.
                && let Ok(other) = screens.capture(Some(i))
            {
                // The one left goes back to its own display mode.
                drop(std::mem::replace(&mut capture, other));
                if request.match_screen {
                    capture.match_screen(request.most);
                }
                // A different monitor is a new prediction chain even at
                // the same resolution and refresh. Drop unsent work only.
                encoder = None;
                refs = References::default();
                source_hz = capture.refresh_hz();
                policy = policy::Policy::new(request, source_hz);
                from.new_generation(&mut policy);
                encoder_size = None;
                monitors_told = None;
                *from.area.lock().unwrap_or_else(|e| e.into_inner()) = capture.area();
                from.keyframe.store(true, Ordering::SeqCst);
                dirty = false;
                refine = 0;
                exact_rows = None;
            }
            from.monitor_switched();
        }
        if from.rematch.swap(false, Ordering::SeqCst) {
            capture.match_screen(request.most);
        }
        if pace.wait(from) {
            continue;
        }
        let gap = from.flow().period();
        let early_poll = pace.early_poll(Instant::now());
        let mut rollback = false;
        if let Some(enc) = &mut encoder {
            // Drain completed outputs before capturing, switching codecs or
            // spending another credit. Preserve the original keyframe flag.
            if let Some(oldest) = refs.inputs.front_mut() {
                let start = Instant::now();
                let result = enc.pending();
                // Charge a poll once to the oldest input, never the time
                // spent waiting for credit or submitting subsequent frames.
                oldest.local += start.elapsed();
                match result {
                    Ok(late) if !late.is_empty() => {
                        refs.pending = false;
                        let input = refs.inputs.pop_front().expect("outstanding picture");
                        if request.tuning.is_some() {
                            times.report(from, out, &policy, enc.engine())?;
                        }
                        let start = pace.before_send(gap);
                        from.sent(start, late.len(), input, Some(enc.engine()));
                        let (w, h) = encoder_size.expect("active encoder");
                        send_video(out, w, h, input.key, enc.format(), late)?;
                        policy.published();
                        times.send.add(start.elapsed());
                        last_sent = Instant::now();
                        continue;
                    }
                    Ok(_) if early_poll => continue,
                    Ok(_) if refs.pending && last_encoded.elapsed() < Duration::from_millis(100) => {
                        // We have credit, the capture slot is due, and only
                        // the outstanding picture prevents further work.
                        let wait = Instant::now();
                        from.wake.wait(Duration::from_millis(2));
                        oldest.local += wait.elapsed();
                        continue;
                    }
                    Ok(_) => {
                        refs.pending = false;
                        from.no_scroll.store(true, Ordering::SeqCst);
                        refs.previous = None;
                    }
                    Err(e) => {
                        if !policy.encoder_failed(&**enc) {
                            return Err(e.into());
                        }
                        encoder = None;
                        dirty = true;
                        continue;
                    }
                }
            }
            let reason = from.credits().observe(&mut policy, enc.format());
            if let Some(reason) = reason {
                if policy.retry(enc.format(), reason) {
                    encoder = None;
                    dirty = true;
                } else if reason == Fallback::Decoder {
                    return Err(PlatformError::Unsupported.into());
                }
            } else if policy.rollback_due(Instant::now()) {
                rollback = true;
                dirty = true;
            }
            from.flow().set_fps(policy.effective());
        }
        let monitors = (capture.monitors(), capture.showing());
        if monitors_told.as_ref() != Some(&monitors) {
            let (list, showing) = &monitors;
            let showing = u8::try_from(*showing).unwrap_or(0);
            let list = list
                .iter()
                .take(usize::from(u8::MAX))
                .map(|m| Monitor { place: m.place.filter(|_| request.places), ..*m })
                .collect();
            out.put(&ScreenUpdate::Monitors { showing, monitors: list })?;
            monitors_told = Some(monitors);
        }
        trail.clear();
        trail.extend(from.pointer.lock().unwrap_or_else(|e| e.into_inner()).iter().copied());
        capture.pointer_put_at(&trail);
        // A fixed rate waits for a new picture until the next slot, so it
        // follows the source's own refresh; none by then is a repeat. A
        // single look per slot would alias against a source at the same
        // rate, seeing one picture twice and skipping the next.
        let start = Instant::now();
        let slot_end = pace.deadline() + gap;
        let timeout = if fixed {
            slot_end.saturating_duration_since(start)
        } else if !refs.inputs.is_empty() || refine > 0 {
            gap.min(Duration::from_millis(33))
        } else {
            Duration::from_millis(100)
        };
        let held = dirty && capture.size().is_some();
        let changed = if held {
            false
        } else if fixed {
            next_by(capture.as_mut(), slot_end, &from.wake)?
        } else {
            capture.next(timeout)?
        };
        let end = Instant::now();
        let timed_out = fixed && !changed && !held && end + Duration::from_micros(500) >= slot_end;
        if changed {
            times.capture.add(start.elapsed());
            if let Some(interval) = capture.frame_interval() {
                times.source.add(interval);
            }
        }
        // Even a pointer-only wake consumes this slot; the next deadline
        // provides the anti-spin bound without another acquisition timeout.
        // At a fixed rate the slots follow one another: the next starts
        // where this one ends, after a new picture or a repeat, and none is
        // skipped for a picture that came late in its slot.
        if !fixed {
            pace.advance(end, gap);
        } else if changed || held || timed_out {
            pace.due(fixed_next(slot_end, end, gap));
        }
        // The monitor moves or changes size with its display mode: input
        // follows it.
        *from.area.lock().unwrap_or_else(|e| e.into_inner()) = capture.area();
        let status = capture.unavailable().map(str::to_owned);
        if status != told {
            out.put(&ScreenUpdate::Status(status.clone().unwrap_or_default()))?;
            if status.is_none() {
                from.keyframe.store(true, Ordering::SeqCst);
            }
            told = status;
            last_sent = Instant::now();
        }
        let recent = |at: &Mutex<Option<Instant>>| {
            at.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < MOVING)
        };
        let stand_in = match capture.stand_in_pointer() {
            // The watcher is moving the pointer and the real one isn't
            // following (Windows refused the input, or the pointer is
            // hidden): it keeps its own, showing why when it can.
            None if recent(&from.moved_at) && !capture.pointer_follows() => {
                Some(if recent(&from.refused_at) { PointerShape::NotAllowed } else { PointerShape::Arrow })
            }
            shape => shape,
        };
        if pointer_told != Some(stand_in) {
            out.put(&ScreenUpdate::Pointer(stand_in))?;
            pointer_told = Some(stand_in);
        }
        if changed {
            dirty = true;
            refine = passes(encoder.as_deref());
        }
        let idle_slot = timed_out && encoder.as_ref().is_some_and(|e| e.format().codec != VideoCodec::Lossless);
        let Some((width, height)) = capture.size().filter(|_| told.is_none()) else {
            dirty = false;
            continue;
        };
        if from.flow().waiting(Instant::now()) {
            continue;
        }
        let mut key = from.keyframe.swap(false, Ordering::SeqCst);
        let recent_input = from.input_at.lock().unwrap_or_else(|e| e.into_inner()).map(|t| t.elapsed());
        let since_change = if exact_rows.is_some_and(|r| r > 0) { Duration::MAX } else { last_work.elapsed() };
        let quiet = recent_input.unwrap_or(Duration::MAX).min(since_change);
        let (mut qp, limit) = {
            let flow = from.flow();
            (flow.motion_qp(), flow.limited_by())
        };
        let mut repeat = false;
        let still = if dirty {
            dirty = false;
            false
        } else if !key && refine > 0 && from.flow().can_refine(quiet) {
            if let Some(row) = exact_rows
                && let Some(frame) = capture.cpu_frame()
                && let Some((packet, next)) = scroll::refine(frame, row)
            {
                last_encoded = pace.before_send(gap);
                last_work = last_encoded;
                from.sent(last_encoded, packet.len(), Submission::default(), None);
                out.put(&ScreenUpdate::Scroll(packet))?;
                times.send.add(last_encoded.elapsed());
                exact_rows = Some(next);
                if next >= frame.height as usize {
                    refine = 0;
                }
                last_sent = Instant::now();
                continue;
            }
            qp = from.flow().refine_qp(refine);
            refine -= 1;
            true
        } else if !key && idle_slot {
            // The same picture at the motion quantizer: the sharp picture is
            // the reference and nothing is left to code, a few hundred bytes.
            // At the sharp quantizer the encoder codes its own noise again
            // in every repeat (about 60 KB at 1920x1080), as sharp.
            repeat = true;
            false
        } else if !key {
            continue;
        } else {
            // Asked for a keyframe of a picture that hasn't changed: as
            // sharp as it was, though repeats went back to motion's.
            sharpening || refine == 0
        };
        let (w, h) = video_size(width, height, Some(request.most));
        let refresh = capture.refresh_hz();
        if encoder_size.is_some_and(|size| size != (w, h)) || refresh != source_hz {
            encoder = None;
            source_hz = refresh;
            policy = policy::Policy::new(request, source_hz);
        }
        // Some transforms always keep one input. Abandon only unsent
        // inputs, and only after a new encoder has successfully opened.
        let switched = encoder.as_mut().is_some_and(|enc| {
            if rollback {
                policy.rollback(screens, enc, (w, h))
            } else {
                !key && !still && !repeat && policy.try_software(screens, enc, (w, h), limit, Instant::now())
            }
        });
        if encoder.is_none() || switched {
            if encoder_size.is_some() {
                from.new_generation(&mut policy);
                qp = from.flow().motion_qp();
            }
            if encoder.is_none() {
                encoder = Some(policy.open(screens, w, h)?);
                encoder_size = Some((w, h));
            }
            let enc = encoder.as_ref().expect("active encoder");
            from.flow().set_fps(policy.effective());
            capture.set_gpu(direct(enc.as_ref()) || policy.lazy_capture());
            if request.tuning.is_some() {
                times.reported = None;
                times.report(from, out, &policy, enc.engine())?;
            }
            refs = References::default();
            exact_rows = None;
            sharpening = false;
            applied_qp = None;
            can_set_qp = true;
            key = true;
        }
        if key {
            // Even on a static screen a new decoder may need more than
            // the first packet before it can display its first picture.
            refine = passes(encoder.as_deref());
        }
        let enc = encoder.as_mut().expect("just made");
        if still != sharpening {
            enc.sharpen(still);
            applied_qp = None;
            sharpening = still;
        }
        // A requested keyframe of a still desktop keeps the sharp setting.
        if key && still && qp.is_some() {
            qp = Some(4);
        }
        if let Some(qp) = qp
            && can_set_qp
            && applied_qp != Some(qp)
        {
            if enc.set_qp(qp) {
                applied_qp = Some(qp);
            } else {
                // A driver can accept only one half. Restore Best on
                // both and adapt cadence alone for this encoder.
                enc.sharpen(still);
                can_set_qp = false;
                from.flow().fixed_quality();
                eprintln!("otherdesk: encoder refused QP {qp}, using frame pacing");
            }
        }
        last_encoded = Instant::now();
        if !repeat {
            last_work = last_encoded;
        }
        // Keep the private GPU copy during a texture -> software trial.
        // CPU readback then happens here, not inside next/AcquireNextFrame.
        // An already composed frame cannot prove how much readback cost.
        let unmeasured_readback = policy.lazy_capture() && capture.frame().is_some();
        let texture = if direct(enc.as_ref()) { capture.texture(w, h) } else { None };
        let conversion = texture.as_ref().and_then(|_| capture.conversion_time());
        let frame = if texture.is_none() { capture.cpu_frame() } else { None };
        let prepare = last_encoded.elapsed();
        // Only a native-size frame with a known video reference works.
        // A buffering codec (or a receiver that lost sync) stays on video.
        // A repeat of exact rows can only be another copy, a few bytes:
        // video would put the lossy picture from before the scroll back.
        let use_scroll = qp.is_some()
            && enc.format().codec == VideoCodec::H264
            && (width, height) == (w, h)
            && frame.is_some_and(scroll::supported)
            && !from.no_scroll.load(Ordering::SeqCst);
        let can_copy = use_scroll && from.credits().can_scroll();
        if can_copy
            && let Some(frame) = frame
            && !key
            && !still
            && (!repeat || exact_rows.is_some())
            && let Some(old) = &mut refs.previous
            && let Some((packet, moved)) = scroll::encode(old, frame, exact_rows.is_some())
        {
            if exact_rows == Some(frame.height as usize) {
                refine = 0;
            } else if moved {
                exact_rows = Some(0);
            }
            if !repeat {
                old.bgra.copy_from_slice(&frame.bgra);
            }
            let input = Submission { motion: !repeat, cost: last_encoded.elapsed(), ..Default::default() };
            let send = if repeat { Instant::now() } else { pace.before_send(gap) };
            from.sent(send, packet.len(), input, None);
            out.put(&ScreenUpdate::Scroll(packet))?;
            times.send.add(send.elapsed());
            last_sent = Instant::now();
            continue;
        }
        if repeat && exact_rows.is_some() {
            continue;
        }
        exact_rows = None;
        let start = Instant::now();
        let result = match (&texture, frame) {
            (Some(f), _) => enc.encode_video(f, key),
            (_, Some(f)) => enc.encode(f, key),
            _ => {
                from.keyframe.store(true, Ordering::SeqCst);
                continue;
            }
        };
        let data = match result {
            Ok(data) => data,
            Err(e) => {
                if !policy.encoder_failed(&**enc) {
                    return Err(e.into());
                }
                encoder = None;
                dirty = true;
                continue;
            }
        };
        let local = start.elapsed();
        times.encode.add(local);
        if let Some(cost) = conversion.or_else(|| enc.conversion_time()) {
            times.conversion.add(cost);
        }
        if data.is_empty() && enc.format().codec == VideoCodec::Lossless {
            // Nothing changed, rather than a picture held back.
            continue;
        }
        let restarted = enc.take_restart();
        let motion = !key && !still && !repeat && limit != Some(otherdesk_proto::StreamLimit::Hidden);
        let input = Submission { key, motion, cost: last_encoded.elapsed(), local, prepare, unmeasured_readback };
        let reference = frame.filter(|_| use_scroll && from.credits().may_scroll());
        refs.submitted(input, restarted, data.is_empty(), use_scroll, reference);
        if restarted || (texture.is_some() && !enc.accepts_texture()) {
            // A device error can switch the same encoder to system memory.
            from.new_generation(&mut policy);
            refine = from.flow().passes();
            capture.set_gpu(direct(enc.as_ref()));
            policy.fallback = Some(Fallback::Encoder);
            applied_qp = None;
            can_set_qp = true;
            sharpening = false;
        }
        if !data.is_empty() {
            let input = refs.inputs.pop_front().expect("submitted picture");
            if request.tuning.is_some() {
                times.report(from, out, &policy, enc.engine())?;
            }
            // A repeat follows a slot without change: nothing to space from,
            // and the next moving picture must not wait behind it.
            let send = if repeat { Instant::now() } else { pace.before_send(gap) };
            from.sent(send, data.len(), input, Some(enc.engine()));
            send_video(out, w, h, input.key, enc.format(), data)?;
            policy.published();
            times.send.add(send.elapsed());
            last_sent = Instant::now();
        } else if refs.inputs.len() >= 16 {
            if !policy.encoder_failed(&**enc) {
                return Err(PlatformError::Unsupported.into());
            }
            encoder = None;
            dirty = true;
        } else {
            pace.buffered(Instant::now());
        }
    }
    Ok(())
}

/// Takes thumbnails of every monitor while the watcher asks for them,
/// readying the ones that changed for [`stream`] to send, until the
/// stream ends.
/// Where a fixed rate's next slot starts, after one that should have ended
/// at `slot_end` ended at `end`: on the grid, so a late wake is made up in
/// the next slot, unless it is half a slot late or more.
fn fixed_next(slot_end: Instant, end: Instant, gap: Duration) -> Instant {
    if end.saturating_duration_since(slot_end) < gap / 2 { slot_end } else { end }
}

/// The longest a capture's own wait may overrun its timeout. DXGI waits in
/// whole milliseconds on the system timer, which ticks every 15.6 ms unless
/// a program raises its resolution, and Windows 11 ignores that for
/// programs out of sight, as a host often is.
const CAPTURE_TICK: Duration = Duration::from_micros(16_625);

/// A new picture before `end`, waiting no later. The capture waits by
/// itself only while its timer can't overrun `end`; for the rest it is
/// asked every millisecond, between waits on the precise timer.
fn next_by(capture: &mut dyn Capture, end: Instant, clock: &impl timing::Clock) -> otherdesk_platform::Result<bool> {
    loop {
        let left = end.saturating_duration_since(clock.now());
        if left > CAPTURE_TICK {
            if capture.next(left - CAPTURE_TICK)? {
                return Ok(true);
            }
            continue;
        }
        if capture.next(Duration::ZERO)? {
            return Ok(true);
        }
        if left.is_zero() {
            return Ok(false);
        }
        clock.pause(left.min(Duration::from_millis(1)));
    }
}

fn take_thumbnails(screens: &dyn Screens, from: &FromWatcher) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut sent: Vec<u64> = Vec::new();
    let mut size_sent = None;
    while !from.done.load(Ordering::SeqCst) {
        let Some(size) = *from.thumbnails.lock().unwrap_or_else(|e| e.into_inner()) else {
            // Asked again later: send them all then.
            sent.clear();
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        if size_sent != Some(size) {
            sent.clear();
            size_sent = Some(size);
        }
        let started = Instant::now();
        let frames = screens.thumbnails(size).unwrap_or_default();
        sent.resize(frames.len(), 0);
        let mut ready = Vec::new();
        for (i, frame) in frames.iter().enumerate().take(usize::from(u8::MAX)) {
            let mut hasher = DefaultHasher::new();
            frame.bgra.hash(&mut hasher);
            (frame.width, frame.height).hash(&mut hasher);
            let hash = hasher.finish() | 1;
            if sent[i] == hash {
                continue;
            }
            if let Some(png) = encode_thumbnail(frame) {
                sent[i] = hash;
                ready.push((i as u8, png));
            }
        }
        if !ready.is_empty() {
            let mut queue = from.thumbnails_ready.lock().unwrap_or_else(|e| e.into_inner());
            // Newer ones replace any not sent yet.
            queue.retain(|(m, _)| !ready.iter().any(|(r, _)| r == m));
            queue.extend(ready);
        }
        while started.elapsed() < THUMBNAIL_EVERY && !from.done.load(Ordering::SeqCst) {
            let now = *from.thumbnails.lock().unwrap_or_else(|e| e.into_inner());
            if now != Some(size) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// A thumbnail as a PNG file (RGB, quick to make: thumbnails go often).
fn encode_thumbnail(frame: &Frame) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let rgb: Vec<u8> = frame.bgra.as_chunks::<4>().0.iter().flat_map(|&[b, g, r, _]| [r, g, b]).collect();
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgb).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// A thumbnail sent by [`encode_thumbnail`], no bigger than any asked for.
fn decode_thumbnail(bytes: &[u8]) -> Option<Frame> {
    let most = THUMBNAIL_MOST.0 as usize * THUMBNAIL_MOST.1 as usize * 4;
    decode_png(bytes, THUMBNAIL_MOST, most)
}

fn decode_png(bytes: &[u8], limit: (u32, u32), most: usize) -> Option<Frame> {
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(bytes), png::Limits { bytes: most });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    if reader.info().width > limit.0 || reader.info().height > limit.1 {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let pixels = &buf[..info.buffer_size()];
    let bgra: Vec<u8> = match info.color_type {
        png::ColorType::Rgb => pixels.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [b, g, r, 255]).collect(),
        png::ColorType::Rgba => pixels.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, _]| [b, g, r, 255]).collect(),
        _ => return None,
    };
    Some(Frame { width: w, height: h, bgra })
}

fn send_video(
    out: &ToWatcher,
    width: u32,
    height: u32,
    keyframe: bool,
    format: VideoFormat,
    data: Vec<u8>,
) -> crate::Result<()> {
    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
        return Err(crate::Error::Protocol);
    };
    out.put(&ScreenUpdate::Video { width, height, keyframe, format, data })?;
    Ok(())
}

/// Sends this computer's sound while the watcher wants it and this
/// computer shares it, telling the watcher whether it does, until the
/// stream ends. Captured only while sent.
fn send_sound(
    inner: &Inner,
    screens: &dyn Screens,
    out: &ToWatcher,
    from: &FromWatcher,
    link: mpsc::Receiver<SecureWriter>,
) {
    let mut dedicated = None;
    let mut told = None;
    let mut checked: Option<Instant> = None;
    let mut shared = false;
    let mut unsupported = false;
    let mut failed_at: Option<Instant> = None;
    let mut capture: Option<Box<dyn SoundCapture>> = None;
    let mut encoder: Option<SoundEncoder> = None;
    let mut samples = Vec::new();
    while !from.done.load(Ordering::SeqCst) {
        if checked.is_none_or(|t| t.elapsed() >= SOUND_CHECK_EVERY) {
            checked = Some(Instant::now());
            shared = inner.settings().share_sound;
        }
        let wanted = shared && !unsupported && from.sound.load(Ordering::SeqCst);
        if wanted && capture.is_none() && failed_at.is_none_or(|t| t.elapsed() >= SOUND_RETRY_AFTER) {
            match screens.sound() {
                Ok(c) => {
                    capture = Some(c);
                    failed_at = None;
                }
                Err(PlatformError::Unsupported) => unsupported = true,
                Err(e) => {
                    if failed_at.is_none() {
                        eprintln!("otherdesk: can't capture this computer's sound: {e}");
                    }
                    failed_at = Some(Instant::now());
                }
            }
        }
        let offered = shared && !unsupported;
        if told != Some(offered) {
            if out.put(&ScreenUpdate::Sound { shared: offered }).is_err() {
                return;
            }
            told = Some(offered);
        }
        let Some(c) = capture.as_mut().filter(|_| wanted) else {
            // Nothing captured while nobody listens.
            capture = None;
            encoder = None;
            samples.clear();
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        if c.read(&mut samples, Duration::from_millis(20)).is_err() {
            capture = None;
            continue;
        }
        while samples.len() >= SOUND_FRAME {
            let frame: Vec<f32> = samples.drain(..SOUND_FRAME).collect();
            if frame.iter().all(|s| s.abs() < SILENCE) {
                continue;
            }
            let enc = match &mut encoder {
                Some(e) => e,
                None => match SoundEncoder::new() {
                    Ok(e) => encoder.insert(e),
                    Err(e) => {
                        eprintln!("otherdesk: can't encode sound: {e}");
                        return;
                    }
                },
            };
            let Ok(packet) = enc.encode(&frame) else { continue };
            let update = ScreenUpdate::Audio(packet);
            if let Ok(writer) = link.try_recv() {
                dedicated = Some(writer);
            }
            if let Some(writer) = &mut dedicated {
                if write_update(writer, &update).is_ok() {
                    continue;
                }
                writer.shutdown();
                dedicated = None;
            }
            if out.put(&update).is_err() {
                return;
            }
        }
    }
}

/// A high-polling mouse can outrun the network. Combine only adjacent
/// hovers or relative moves still waiting for the writer. An idle writer
/// wakes on the very first move.
#[derive(Clone)]
struct Outbox {
    ready: mpsc::Sender<()>,
    pending: Arc<Mutex<Commands>>,
}

#[derive(Default)]
struct Commands {
    queue: VecDeque<(Message, Instant)>,
    // At the producer, even after the writer has taken the button press.
    buttons: otherdesk_platform::Held,
    input_wait: Option<Duration>,
}

impl Commands {
    fn push(&mut self, message: Message, now: Instant, ready: &mpsc::Sender<()>) -> Result<(), mpsc::SendError<()>> {
        if let Some((Message::Input(last), queued)) = self.queue.back_mut()
            && let Message::Input(next) = &message
        {
            match (last, next) {
                (InputEvent::MouseTo { x, y }, InputEvent::MouseTo { x: nx, y: ny }) if self.buttons.is_empty() => {
                    (*x, *y) = (*nx, *ny);
                    *queued = now;
                    return Ok(());
                }
                (InputEvent::MouseMove { dx, dy }, InputEvent::MouseMove { dx: x, dy: y }) => {
                    // The first delta still travels in the sum. Keep its age
                    // and start another packet if either axis would overflow.
                    if let (Some(x), Some(y)) = (dx.checked_add(*x), dy.checked_add(*y)) {
                        (*dx, *dy) = (x, y);
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        // The receiver takes this same lock before popping the message.
        ready.send(())?;
        if let Message::Input(event @ InputEvent::MouseButton { .. }) = &message {
            self.buttons.track(event);
        }
        self.queue.push_back((message, now));
        Ok(())
    }

    fn pop(&mut self, now: Instant) -> Message {
        let (message, queued) = self.queue.pop_front().expect("one wake per message");
        if matches!(message, Message::Input(_)) {
            self.input_wait = self.input_wait.max(Some(now.saturating_duration_since(queued)));
        }
        message
    }
}

impl Outbox {
    fn channel() -> (Self, impl Iterator<Item = Message>) {
        let (ready, wake) = mpsc::channel();
        let out = Self { ready, pending: Arc::default() };
        let pending = out.pending.clone();
        let messages =
            wake.into_iter().map(move |()| pending.lock().unwrap_or_else(|e| e.into_inner()).pop(Instant::now()));
        (out, messages)
    }

    fn send(&self, message: Message) -> Result<(), mpsc::SendError<()>> {
        let now = Instant::now();
        if let Some(t) = trace::get() {
            match &message {
                Message::Thumbnails(size) => t.line(now, format_args!("ask thumbnails={size:?}")),
                Message::ShowMonitor(i) => t.line(now, format_args!("ask monitor={i}")),
                Message::Visible(visible) => t.line(now, format_args!("ask visible={visible}")),
                Message::Keyframe => t.line(now, "ask keyframe"),
                _ => {}
            }
        }
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).push(message, now, &self.ready)
    }

    /// Peak input wait up to dequeue, since the previous reading.
    fn take_input_wait(&self) -> Option<Duration> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).input_wait.take()
    }
}

/// The credit was already returned at decode. Only the viewer knows when
/// losing a presentation also lost the last usable picture.
fn present(
    viewer: &Arc<dyn Viewer>,
    frame: VideoFrame,
    codec: VideoCodec,
    arrived: Instant,
    meter: &mut StreamMeter,
    out: &Outbox,
    traced: Option<(&'static trace::Trace, u64)>,
) {
    let (width, height) = match &frame {
        VideoFrame::Cpu(f) => (f.width as u16, f.height as u16),
        #[cfg(windows)]
        VideoFrame::Gpu(f) => (f.width as u16, f.height as u16),
    };
    let recovery = out.clone();
    let presented = meter.presenting(width, height, codec, arrived, Some(Arc::downgrade(viewer)), move || {
        let _ = recovery.send(Message::Keyframe);
    });
    let Some((trace, n)) = traced else { return viewer.present_video(frame, presented) };
    viewer.present_video(
        frame,
        Box::new(move |ok| {
            let now = Instant::now();
            let after = now.saturating_duration_since(arrived).as_secs_f64() * 1000.;
            trace.line(now, format_args!("drawn n={n} after={after:.1} ok={ok}"));
            presented(ok)
        }),
    );
}

/// Shows `peer`'s screen in `viewer` until the connection ends or
/// `stream` is told to stop; its `closer` gets the connection so another
/// thread can end it sooner. (Shutting a socket down from another thread doesn't
/// always work on Windows, but the other side sends something every
/// [`IDLE_EVERY`] at least, so `stopping` is seen soon after anyway.)
fn watch(
    inner: &Arc<Inner>,
    peer: DeviceId,
    name: &str,
    viewer: &Arc<dyn Viewer>,
    stream: &Stream,
) -> crate::Result<()> {
    let Stream { closer, stopping, hearing, turn, .. } = stream;
    let screens = inner.screens.clone().ok_or(PlatformError::Unsupported)?;
    // The window stops sending input, offering monitors and sound, however
    // this ends; and before it starts, if the stream before didn't.
    let window = Window { viewer: viewer.as_ref(), hearing, turn };
    window.clear();
    let online = inner.internet().is_some();
    let (connected, known, over_internet) = {
        let st = inner.state();
        let route = st.sessions.get(&peer).filter(|s| s.phase == Phase::Connected).map(|s| s.route);
        let paired = st.paired.get(&peer);
        (
            route,
            paired.map(|p| p.addrs.clone()).unwrap_or_default(),
            online && paired.is_some_and(|p| p.internet.is_some()),
        )
    };
    // Its screen host first, where there is one: it shows the screen
    // locked and signed out too. Then its Otherdesk, while connected.
    let tries: Vec<(Route, Target, Duration)> = match connected {
        Some(route) => vec![(route, Target::Screen, HOST_TIMEOUT), (route, Target::Main, CONNECT_TIMEOUT)],
        None => known
            .iter()
            .map(|at| (Route::Lan(*at), Target::Screen, HOST_TIMEOUT))
            .chain(over_internet.then_some((Route::Internet, Target::Screen, HOST_TIMEOUT)))
            .collect(),
    };
    let mut why = crate::Error::NotFound;
    let mut opened = None;
    for (route, target, timeout) in tries {
        if stopping.load(Ordering::SeqCst) {
            return Ok(());
        }
        match open_stream(inner, peer, viewer.as_ref(), closer, (route, target, timeout), hearing) {
            Ok((ch, serial)) => {
                opened = Some((ch, serial, route, target));
                break;
            }
            // An authenticated Hello outweighs silence from another address.
            Err(e) if !matches!(why, crate::Error::Version(_)) => why = e,
            Err(_) => {}
        }
    }
    let (ch, serial, route, target) = opened.ok_or(why)?;
    let enhanced = serial.is_some();
    let mut audio_session = serial;
    let settings = inner.settings().stream;
    let mut allow_scroll = enhanced && settings.adaptive != Adaptive::Off;
    let mut last_feedback = None;
    let mut failures = 0u8;
    let mut without_picture = 0u32;
    let mut previous: Option<Frame> = None;
    ch.reader.tcp().set_read_timeout(Some(IDLE_TIMEOUT))?;
    // Made for the format the pictures come in.
    let mut decoder: Option<(Box<dyn Decoder>, VideoFormat)> = None;

    // What we send goes through a thread of its own, so the window's
    // input never waits for the network.
    let (out, to_send) = Outbox::channel();
    let mut writer = ch.writer;
    spawn("otherdesk-screen-out", move || {
        for msg in to_send {
            if write_message(&mut writer, &msg).is_err() {
                break;
            }
        }
        writer.shutdown();
    });
    let Some(taking) = window.take().filter(|_| !stopping.load(Ordering::SeqCst)) else { return Ok(()) };
    let input = out.clone();
    let trace = trace::get();
    let moved = Mutex::new(None::<Instant>);
    viewer.set_input(Some(Arc::new(move |event| {
        // Which button or key is nobody's business: only that one was.
        match (trace, &event) {
            // The pointer moves a hundred times a second: a line for every
            // tenth of a second it does.
            (Some(t), InputEvent::MouseTo { .. } | InputEvent::MouseMove { .. }) => {
                let now = Instant::now();
                let mut last = moved.lock().unwrap_or_else(|e| e.into_inner());
                if last.is_none_or(|at| now.duration_since(at) >= Duration::from_millis(100)) {
                    *last = Some(now);
                    t.line(now, "input move");
                }
            }
            (Some(t), InputEvent::MouseButton { pressed, .. }) => {
                t.line(Instant::now(), format_args!("input button pressed={pressed}"));
            }
            (Some(t), InputEvent::Key { pressed, .. }) => {
                t.line(Instant::now(), format_args!("input key pressed={pressed}"))
            }
            _ => {}
        }
        let _ = input.send(Message::Input(event));
    })));
    if let Some(t) = trace {
        t.line(Instant::now(), format_args!("stream otherdesk {} {settings:?}", env!("CARGO_PKG_VERSION")));
    }
    let mut pictures = 0u64;
    let pick = out.clone();
    viewer.set_pick(Some(Arc::new(move |i| {
        let _ = pick.send(Message::ShowMonitor(u8::try_from(i).unwrap_or(0)));
    })));
    let peek = out.clone();
    viewer.set_thumbnails(Some(Arc::new(move |size| {
        let size = size.map(|(w, h)| (u16::try_from(w).unwrap_or(u16::MAX), u16::try_from(h).unwrap_or(u16::MAX)));
        let _ = peek.send(Message::Thumbnails(size));
    })));
    hearing.asking().1 = Some(out.clone());
    hearing.enhanced.store(enhanced, Ordering::SeqCst);
    if enhanced {
        let _ = out.send(Message::Visible(hearing.visible.load(Ordering::SeqCst)));
    }
    let (choice, home) = (hearing.clone(), Arc::downgrade(inner));
    viewer.set_sound(Some(Arc::new(move |on| {
        // Kept for the next time, and for every computer's screen.
        if let Some(inner) = home.upgrade() {
            inner.set_stream_sound(on);
        }
        choice.wanted.store(on, Ordering::SeqCst);
        choice.ask();
    })));
    drop(taking);
    // What the stream carries, measured as it comes and forgotten when it
    // ends.
    struct Measured<'a>(&'a Inner, DeviceId, &'a Turn);
    impl Drop for Measured<'_> {
        fn drop(&mut self) {
            if self.2.now().is_some() && self.0.state().streams.remove(&self.1).is_some() {
                self.0.changed();
            }
        }
    }
    let _measured = Measured(inner, peer, turn);
    let mut meter = StreamMeter::new(Instant::now());
    let mut known_encoder = None;

    // The other computer's sound: whether it shares it, what the window
    // shows of it, and what plays it here, made when first heard.
    let mut shared = false;
    let mut sound_shown = None;
    let playback = audio::Playback::default();
    // The reader can receive one complete packet while the window's
    // previous picture decodes. A rendezvous bounds read-ahead without
    // losing interdependent packets. Dropping the receiver ends the worker.
    let (ready, updates) = mpsc::sync_channel(0);
    let mut reader = ch.reader;
    spawn("otherdesk-video-in", move || {
        loop {
            let began = Instant::now();
            let update = read_update(&mut reader);
            let end = update.is_err();
            let arrived = Instant::now();
            // How long the network was waited on: none, and the update was
            // here before this computer was ready for it.
            if ready.send((arrived, arrived - began, update)).is_err() || end {
                break;
            }
        }
    });
    let mut showing = false;
    while !stopping.load(Ordering::SeqCst) {
        if meter.ping_due(Instant::now()) {
            let _ = out.send(Message::Ping);
        }
        let (arrived, read, update) = updates.recv().map_err(std::io::Error::other)?;
        let update = update?;
        if stopping.load(Ordering::SeqCst) {
            break;
        }
        if let Some(t) = trace {
            // What else comes on the pictures' own connection, ahead of them.
            let read = read.as_secs_f64() * 1000.;
            match &update {
                ScreenUpdate::Thumbnail { monitor, png } => {
                    t.line(arrived, format_args!("thumbnail monitor={monitor} bytes={} read={read:.1}", png.len()));
                }
                ScreenUpdate::Pointer(shape) => t.line(arrived, format_args!("pointer own={}", shape.is_some())),
                ScreenUpdate::Monitors { showing, monitors } => {
                    t.line(arrived, format_args!("monitors showing={showing} of={}", monitors.len()));
                }
                ScreenUpdate::Status(status) => t.line(arrived, format_args!("status {status:?}")),
                ScreenUpdate::Idle => t.line(arrived, "idle"),
                _ => {}
            }
        }
        meter.arrived(playback.take_bytes());
        meter.arrived(match &update {
            ScreenUpdate::Video { data, .. } => data.len(),
            ScreenUpdate::Audio(packet) | ScreenUpdate::Scroll(packet) => packet.len(),
            ScreenUpdate::Thumbnail { png, .. } => png.len(),
            _ => 0,
        });
        match update {
            ScreenUpdate::Report(report) => {
                let changed = report.encoder != Engine::Unknown
                    && known_encoder.replace(report.encoder).is_some_and(|old| old != report.encoder);
                if changed || meter.remote.is_some_and(|old| old.codec_fps != report.codec_fps) {
                    // A different engine can start a new prediction chain
                    // even at the same nominal rate. Pacing changes cannot.
                    decoder = None;
                    previous = None;
                    last_feedback = None;
                    failures = 0;
                    without_picture = 0;
                }
                if let Some(t) = trace {
                    t.line(arrived, format_args!("report {report:?}"));
                }
                meter.remote = Some(report);
            }
            ScreenUpdate::Video { .. } | ScreenUpdate::Scroll(_) => {
                meter.received_picture();
                meter.queue.add(arrived.elapsed());
                let mut feedback = None;
                let n = pictures;
                pictures += 1;
                let (kind, bytes) = match &update {
                    ScreenUpdate::Video { keyframe: true, data, .. } => ("key", data.len()),
                    ScreenUpdate::Video { data, .. } => ("delta", data.len()),
                    ScreenUpdate::Scroll(packet) => ("scroll", packet.len()),
                    _ => unreachable!(),
                };
                let taken = Instant::now();
                let decoded = match update {
                    ScreenUpdate::Video { width, height, format, data, keyframe } => {
                        if !Frame::plausible(width.into(), height.into()) {
                            return Err(crate::Error::Protocol);
                        }
                        if meter.format != Some(format) {
                            failures = 0;
                            without_picture = 0;
                        }
                        meter.format = Some(format);
                        if decoder.as_ref().is_none_or(|(_, f)| *f != format) {
                            decoder = None;
                            match screens.decoder_with(format, settings.acceleration) {
                                Ok(mut dec) => {
                                    if let Some(fps) = meter.remote.and_then(|r| r.codec_fps) {
                                        dec.set_fps(fps.clamp(1, 120));
                                    }
                                    decoder = Some((dec, format));
                                }
                                Err(e) if meter.remote.is_none() => return Err(e.into()),
                                Err(_) => {}
                            }
                        }
                        let result = if let Some((dec, _)) = &mut decoder {
                            let start = Instant::now();
                            let result = dec.decode_video(&data, u32::from(width), u32::from(height));
                            meter.decode.add(start.elapsed());
                            if let Some(cost) = dec.conversion_time() {
                                meter.conversion.add(cost);
                            }
                            meter.decoder = dec.engine();
                            result
                        } else {
                            meter.decoder = Engine::Unknown;
                            Err(PlatformError::Unsupported)
                        };
                        // A buffered packet is not recovery. Exhausting a
                        // keyframe and every refinement without one picture
                        // must trigger fallback even if the desktop stops.
                        if matches!(result, Ok(Some(_))) {
                            failures = 0;
                            without_picture = 0;
                        } else {
                            without_picture = without_picture.saturating_add(1);
                            if result.is_err() {
                                failures = failures.saturating_add(1);
                            }
                        }
                        let info = FrameFeedback {
                            format,
                            decoder: meter.decoder,
                            failed: decoder.is_none() || failures >= 2 || without_picture > REFINE,
                            scroll_base: allow_scroll
                                && format.codec == VideoCodec::H264
                                && matches!(&result, Ok(Some(VideoFrame::Cpu(f))) if scroll::supported(f)),
                        };
                        if meter.remote.is_some() && (keyframe || last_feedback != Some(info)) {
                            feedback = Some(info);
                            last_feedback = feedback;
                        }
                        result
                    }
                    ScreenUpdate::Scroll(packet) => previous
                        .as_ref()
                        .and_then(|old| scroll::apply(old, &packet))
                        .map(|f| Some(VideoFrame::Cpu(f)))
                        .ok_or(PlatformError::Unsupported),
                    _ => unreachable!(),
                };
                // The window may be the next stream's by now.
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                // A decoder that buffers output has no unambiguous base for
                // a copy. Recover with an ordinary keyframe if a copy arrives.
                if !matches!(decoded, Ok(Some(_))) {
                    allow_scroll = false;
                }
                if let Some(t) = trace {
                    let ms = |d: Duration| d.as_secs_f64() * 1000.;
                    t.line(
                        arrived,
                        format_args!(
                            "pic n={n} kind={kind} bytes={bytes} read={:.1} queued={:.1} call={:.1} got={}",
                            ms(read),
                            ms(taken.saturating_duration_since(arrived)),
                            ms(taken.elapsed()),
                            match &decoded {
                                Ok(Some(_)) => "picture",
                                Ok(None) => "nothing",
                                Err(_) => "error",
                            }
                        ),
                    );
                    // Before the decoder has the next picture.
                    if let Ok(Some(frame)) = &decoded {
                        t.decoded(n, frame.decoding(), arrived);
                    }
                }
                if allow_scroll
                    && decoder.as_ref().is_some_and(|(_, f)| f.codec == VideoCodec::H264)
                    && let Ok(Some(VideoFrame::Cpu(frame))) = &decoded
                    && scroll::supported(frame)
                {
                    if let Some(old) = &mut previous
                        && (old.width, old.height) == (frame.width, frame.height)
                    {
                        old.bgra.copy_from_slice(&frame.bgra);
                    } else {
                        previous = Some(frame.clone());
                    }
                } else {
                    previous = None;
                }
                let _ = out.send(if enhanced {
                    Message::FrameDone {
                        // The credit covers the queue and reference copy too.
                        // `meter.decode` above times only the decoder call.
                        decode_us: arrived.elapsed().as_micros().min(u32::MAX.into()) as u32,
                        busy: meter.display_busy(),
                        feedback,
                    }
                } else {
                    Message::Shown
                });
                match decoded {
                    Ok(Some(frame)) => {
                        if !showing {
                            viewer.status("");
                            showing = true;
                        }
                        let format = decoder.as_ref().expect("decoded picture").1;
                        present(viewer, frame, format.codec, arrived, &mut meter, &out, trace.map(|t| (t, n)));
                    }
                    Ok(None) => {}
                    Err(_) => {
                        // Start over at the next keyframe.
                        decoder = None;
                        let _ = out.send(Message::Keyframe);
                    }
                }
            }
            ScreenUpdate::Status(s) if s.is_empty() => {}
            ScreenUpdate::Status(s) => {
                viewer.status(&format!("{name}: {s}"));
                showing = false;
            }
            ScreenUpdate::Idle => {}
            ScreenUpdate::Pointer(shape) => viewer.pointer(shape),
            ScreenUpdate::Monitors { showing, monitors } => viewer.monitors(&monitors, usize::from(showing)),
            ScreenUpdate::Thumbnail { monitor, png } => {
                if let Some(frame) = decode_thumbnail(&png) {
                    viewer.thumbnail(usize::from(monitor), frame);
                }
            }
            ScreenUpdate::Shortcuts(offered) => viewer.shortcuts(&offered),
            ScreenUpdate::Sound { shared: now } => {
                shared = now;
                hearing.understood.store(true, Ordering::SeqCst);
                hearing.ask();
            }
            ScreenUpdate::Audio(packet) if shared && hearing.on() => {
                playback.inline(&*screens, &packet);
            }
            // Sent before the other computer heard it should stop.
            ScreenUpdate::Audio(_) => {}
            ScreenUpdate::Pong => {
                meter.trips.answered(arrived);
            }
        }
        if let Some(mut reading) = meter.reading(Instant::now()) {
            reading.input_wait_max = out.take_input_wait();
            // An older screen's side doesn't answer on the stream: the
            // connection's own latency stands in.
            let latency = reading.latency.or_else(|| {
                let st = inner.state();
                st.sessions.get(&peer).and_then(|s| s.round_trips.latency(Instant::now()))
            });
            viewer.signal(Some(signal(&reading, latency)));
            inner.state().streams.insert(peer, reading);
            inner.changed();
        }
        let show = shared.then(|| hearing.wanted.load(Ordering::SeqCst));
        if show != sound_shown {
            viewer.sound(show);
            sound_shown = show;
        }
        playback.set_shared(shared, hearing.on());
        if shared
            && hearing.on()
            && let Some(serial) = audio_session.take()
        {
            playback.connect(inner, peer, route, target, serial, hearing);
        }
    }
    Ok(())
}

/// Whose a window is: a stream that starts takes it from the one before,
/// which may be slow to see that it should end and must not undo what the
/// new one set up by then.
struct Turn {
    window: Arc<Mutex<Turns>>,
    mine: u64,
}

#[derive(Default)]
struct Turns {
    /// The latest stream started for the window.
    latest: u64,
    /// A stream gave the window somewhere to send input.
    filled: bool,
}

impl Turn {
    fn next(window: &Arc<Mutex<Turns>>) -> Self {
        let mut turns = window.lock().unwrap_or_else(|e| e.into_inner());
        turns.latest += 1;
        Turn { window: window.clone(), mine: turns.latest }
    }

    /// The window, while it is still this stream's: no other can take it
    /// until this is dropped.
    fn now(&self) -> Option<std::sync::MutexGuard<'_, Turns>> {
        Some(self.window.lock().unwrap_or_else(|e| e.into_inner())).filter(|t| t.latest == self.mine)
    }
}

/// What a stream sets up in its window, and clears as it ends.
struct Window<'a> {
    viewer: &'a dyn Viewer,
    hearing: &'a Hearing,
    turn: &'a Turn,
}

impl Window<'_> {
    fn take(&self) -> Option<std::sync::MutexGuard<'_, Turns>> {
        let mut turns = self.turn.now()?;
        turns.filled = true;
        Some(turns)
    }

    fn clear(&self) {
        self.hearing.asking().1 = None;
        let Some(mut turns) = self.turn.now().filter(|t| t.filled) else { return };
        turns.filled = false;
        self.viewer.set_input(None);
        self.viewer.set_pick(None);
        self.viewer.set_thumbnails(None);
        self.viewer.set_sound(None);
        self.viewer.monitors(&[], 0);
        self.viewer.shortcuts(&[]);
        self.viewer.sound(None);
        self.viewer.signal(None);
    }
}

impl Drop for Window<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// What a viewer shows of the stream into it: the quality of the
/// connection, then its delay and what it carries.
fn signal(reading: &Streaming, latency: Option<Latency>) -> Signal {
    let quality = latency.map(|l| l.quality());
    let mut detail = Vec::new();
    if let Some(l) = latency {
        detail.push(millis(l.round_trip));
    }
    detail.push(megabits(reading.bits_per_second));
    detail.push(format!("{:.0} fps", reading.pictures_per_second));
    Signal {
        bars: quality.map_or(0, |q| q.bars()),
        words: quality.map_or_else(|| "Measuring the connection…".to_owned(), |q| format!("{} connection", q.word())),
        detail: detail.join(" · "),
    }
}

/// Whether the other computer's sound plays here: while the person wants
/// it (the setting, or the window's Sound button) and its desktop shows.
/// The other computer is asked as either changes, so it sends sound only
/// while it plays.
#[derive(Default)]
struct Hearing {
    wanted: AtomicBool,
    visible: AtomicBool,
    /// The other computer offers sound, so it may be asked for it (one on
    /// an older version knows nothing of it, and must not be).
    understood: AtomicBool,
    enhanced: AtomicBool,
    /// What it was last asked for, and the way to ask it while streaming.
    asked: Mutex<(bool, Option<Outbox>)>,
}

impl Hearing {
    fn new(wanted: bool) -> Self {
        Hearing { wanted: AtomicBool::new(wanted), visible: AtomicBool::new(true), ..Default::default() }
    }

    fn on(&self) -> bool {
        self.wanted.load(Ordering::SeqCst) && self.visible.load(Ordering::SeqCst)
    }

    fn asking(&self) -> std::sync::MutexGuard<'_, (bool, Option<Outbox>)> {
        self.asked.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Asks the other computer for its sound, or to stop it, if that
    /// changed since it was last asked.
    fn ask(&self) {
        let on = self.on();
        let mut asked = self.asking();
        if self.understood.load(Ordering::SeqCst)
            && asked.0 != on
            && let Some(out) = &asked.1
        {
            let _ = out.send(Message::Sound(on));
            asked.0 = on;
        }
    }
}

/// Where the screen host listens.
pub(crate) fn screen_port(_peer: DeviceId) -> u16 {
    #[cfg(test)]
    if let Some((_, port)) = tests::SCREEN_PORTS.lock().unwrap().iter().find(|(id, _)| *id == _peer) {
        return *port;
    }
    SCREEN_PORT
}

/// Connects to `peer` (`to`: how, which listener and how long to wait)
/// and asks for the screen: the connection, once the stream starts.
fn open_stream(
    inner: &Arc<Inner>,
    peer: DeviceId,
    viewer: &dyn Viewer,
    closer: &Mutex<Option<TcpStream>>,
    to: (Route, Target, Duration),
    hearing: &Hearing,
) -> crate::Result<(Channel, Option<u64>)> {
    let screens = inner.screens.clone().ok_or(PlatformError::Unsupported)?;
    let (route, target, timeout) = to;
    let tcp = inner.open(peer, route, target, timeout)?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    *closer.lock().unwrap_or_else(|e| e.into_inner()) = Some(tcp.try_clone()?);
    let mut ch = secure::connect(tcp, &inner.me)?;
    if ch.remote != peer {
        return Err(crate::Error::Handshake("a different computer answered"));
    }
    // This dedicated connection starts with the host's Hello. Do not send
    // any stream request to a build which would silently ignore its policy.
    match read_message(&mut ch.reader)? {
        Message::Hello { version, .. } if version == PROTOCOL_VERSION => {}
        Message::Hello { version, .. } => return Err(crate::Error::Version(version)),
        _ => return Err(crate::Error::Protocol),
    }
    let (width, height) = viewer.screen_size().unwrap_or((u32::MAX, u32::MAX));
    let size = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
    let wanted = inner.settings().stream;
    let mut codecs = screens.decoders();
    if let Some(first) = wanted.codec {
        codecs.sort_by_key(|&c| c != first);
    }
    let watch = Message::Watch {
        width: size(width),
        height: size(height),
        quality: wanted.quality,
        in_flight: wanted.in_flight,
        codecs,
        match_screen: wanted.match_resolution,
        sound: Some(hearing.on()),
        places: true,
        adaptive: Some(wanted.adaptive),
        tuning: Some(StreamTuning {
            profile: wanted.profile,
            fps: wanted.fps,
            chroma: wanted.chroma,
            acceleration: wanted.acceleration,
            preferred: wanted.codec,
            refresh_hz: viewer.refresh_hz(),
        }),
    };
    hearing.asking().0 = hearing.on();
    write_message(&mut ch.writer, &watch)?;
    let serial = match read_message(&mut ch.reader)? {
        Message::ScreenStart => None,
        Message::ScreenReady(id) => Some(id),
        Message::ScreenError(e) => return Err(std::io::Error::other(e).into()),
        _ => return Err(crate::Error::Protocol),
    };
    Ok((ch, serial))
}

/// A desktop tied to a computer: its window, and the stream into it.
struct View {
    computer: DeviceId,
    viewer: Arc<dyn Viewer>,
    stream: Option<Stream>,
    turns: Arc<Mutex<Turns>>,
    /// The stream before, told to end then: the next one waits for it, so
    /// the window and the other computer's display mode are free.
    ending: Option<(Arc<OnceLock<Option<u16>>>, Instant)>,
    /// When the desktop stopped showing.
    left_at: Option<Instant>,
    retry_at: Option<Instant>,
    incompatible: Option<u16>,
    told: String,
    /// Whether the window was last told to keep the connection's numbers
    /// on the screen: told again only when the setting changes, so a
    /// choice made in the window isn't undone before it is saved.
    pinned: Option<bool>,
    /// Since when, and when last, it was sent Wake-on-LAN packets while
    /// not connected.
    waking: Option<(Instant, Instant)>,
}

#[derive(Clone)]
struct Stream {
    /// What it asked the other computer for.
    settings: StreamSettings,
    /// How the computer was connected when it started, if it was.
    route: Option<Route>,
    closer: Arc<Mutex<Option<TcpStream>>>,
    stopping: Arc<AtomicBool>,
    /// Set on completion, with the incompatible protocol if one answered.
    finished: Arc<OnceLock<Option<u16>>>,
    hearing: Arc<Hearing>,
    turn: Arc<Turn>,
}

impl Stream {
    fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(tcp) = self.closer.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tcp.shutdown(Shutdown::Both);
        }
    }
}

impl View {
    fn end_stream(&mut self) {
        if let Some(s) = self.stream.take() {
            s.stop();
            self.ending = Some((s.finished, Instant::now()));
        }
    }

    /// Whether the stream before still has to end, for so long at most.
    fn ending(&mut self) -> bool {
        self.ending = self.ending.take().filter(|(done, told)| done.get().is_none() && told.elapsed() < END_WAIT);
        self.ending.is_some()
    }

    fn status(&mut self, text: String) {
        if self.told != text {
            self.viewer.status(&text);
            self.told = text;
        }
    }
}

/// Keeps a window on each desktop tied to a computer, streaming while the
/// desktop shows.
pub(crate) fn desktops_loop(inner: Weak<Inner>, mut desktops: Box<dyn Desktops>) {
    let mut views: HashMap<DesktopId, View> = HashMap::new();
    loop {
        let Some(node) = inner.upgrade() else { break };
        if node.stopped.load(Ordering::SeqCst) {
            break;
        }
        let Some(screens) = node.screens.clone() else { break };
        let list = desktops.list().unwrap_or_default();
        let current = desktops.current().ok();
        let ties: HashMap<DesktopId, DeviceId> = node
            .settings()
            .desktops
            .iter()
            .filter_map(|(d, c)| Some((DesktopId(d.clone()), DeviceId::from_hex(c)?)))
            .collect();

        let seen: Vec<DesktopView> = list
            .iter()
            .map(|d| DesktopView {
                id: d.id.clone(),
                name: d.name.clone(),
                current: current.as_ref() == Some(&d.id),
                computer: ties.get(&d.id).copied(),
            })
            .collect();
        let changed = {
            let mut st = node.state();
            let changed = st.desktops != seen;
            st.desktops = seen;
            changed
        };
        if changed {
            node.changed();
        }

        // Close windows whose desktop is gone or tied elsewhere now.
        views.retain(|desktop, view| {
            let keep = list.iter().any(|d| d.id == *desktop) && ties.get(desktop) == Some(&view.computer);
            if !keep && let Some(s) = &view.stream {
                s.stop();
            }
            keep
        });
        for (desktop, computer) in &ties {
            if views.contains_key(desktop) || !list.iter().any(|d| d.id == *desktop) {
                continue;
            }
            let name = computer_name(&node, *computer);
            match screens.viewer(&format!("{name} – Otherdesk"), Some(desktop)) {
                Ok(viewer) => {
                    // Kept for the next time, and for every computer's
                    // screen.
                    let home = Arc::downgrade(&node);
                    viewer.set_pin_signal(Some(Arc::new(move |on| {
                        if let Some(inner) = home.upgrade() {
                            inner.set_stream_overlay(on);
                        }
                    })));
                    views.insert(
                        desktop.clone(),
                        View {
                            computer: *computer,
                            viewer,
                            stream: None,
                            turns: Arc::default(),
                            ending: None,
                            left_at: None,
                            retry_at: None,
                            incompatible: None,
                            told: String::new(),
                            pinned: None,
                            waking: None,
                        },
                    );
                }
                Err(e) => eprintln!("otherdesk: can't open a window for {name}'s screen: {e}"),
            }
        }

        let now = Instant::now();
        let stream_settings = node.settings().stream;
        for (desktop, view) in &mut views {
            let name = computer_name(&node, view.computer);
            let (route, known, can_wake, last) = {
                let st = node.state();
                let paired = st.paired.get(&view.computer);
                (
                    st.sessions.get(&view.computer).filter(|s| s.phase == Phase::Connected).map(|s| s.route),
                    paired.is_some_and(|p| !p.addrs.is_empty()),
                    paired.is_some_and(|p| !p.macs.is_empty()),
                    paired.map(|p| p.addrs.clone()).unwrap_or_default(),
                )
            };
            let connected = route.is_some();
            let visible = current.as_ref() == Some(desktop);
            // Its packets reach it only from its own network.
            let away = can_wake && !connected && visible && !crate::wake::on_its_network(&last);
            if visible {
                view.left_at = None;
            } else if view.left_at.is_none() {
                view.viewer.leave_desktop();
                view.left_at = Some(now);
            }
            if let Some(&version) = view.stream.as_ref().and_then(|s| s.finished.get()) {
                view.incompatible = version;
                view.stream = None;
                view.told.clear();
            }
            // Asked for another quality: start again, right away.
            if view.stream.as_ref().is_some_and(|s| s.settings.restarts_for(&stream_settings)) {
                view.end_stream();
                view.retry_at = None;
            }
            // Over the internet, and connected on the local network now:
            // start again there, right away.
            let closer = matches!(route, Some(Route::Lan(_)));
            if view.stream.as_ref().is_some_and(|s| closer && s.route == Some(Route::Internet)) {
                view.end_stream();
                view.retry_at = None;
            }
            if view.pinned != Some(stream_settings.overlay) {
                view.viewer.pin_signal(stream_settings.overlay);
                view.pinned = Some(stream_settings.overlay);
            }
            // Heard only while it shows, as the setting says now.
            if let Some(s) = &view.stream {
                if s.hearing.visible.swap(visible, Ordering::SeqCst) != visible
                    && s.hearing.enhanced.load(Ordering::SeqCst)
                    && let Some(out) = &s.hearing.asking().1
                {
                    let _ = out.send(Message::Visible(visible));
                }
                s.hearing.wanted.store(stream_settings.sound, Ordering::SeqCst);
                s.hearing.ask();
            }
            let lingering = view.left_at.is_some_and(|t| now - t < LINGER);
            // Not connected, it may still be there, asleep (woken while it
            // shows) or with nobody signed in (its screen host answers).
            if connected || !visible || view.incompatible.is_some() {
                view.waking = None;
            } else if can_wake && !away && view.waking.is_none_or(|(_, last)| now - last >= WAKE_EVERY) {
                let since = view.waking.map_or(now, |(since, _)| since);
                view.waking = Some((since, now));
                if let Err(e) = node.wake(view.computer) {
                    eprintln!("otherdesk: can't wake {name}: {e}");
                }
            }
            if view.stream.is_none()
                && let Some(version) = view.incompatible
            {
                view.status(format!("Can't show {name}'s screen: {}", crate::Error::Version(version)));
            } else if !connected && view.stream.is_none() {
                view.status(match view.waking {
                    Some((since, _)) if now - since < WAKING_FOR => format!("Waking {name} up…"),
                    Some(_) => format!("{name} isn't connected, and didn't wake up"),
                    None if away => format!("{name} isn't connected. It can be woken up only from its own network"),
                    None => format!("{name} isn't connected"),
                });
            }
            let ending = view.ending();
            match (&view.stream, (connected || known) && (visible || lingering)) {
                (Some(_), false) => view.end_stream(),
                (None, true) if visible && !ending && view.retry_at.is_none_or(|t| now >= t) => {
                    // Not connected, it's a quiet try at its screen host:
                    // what the window says stays.
                    if connected {
                        view.status(format!("Connecting to {name}…"));
                    }
                    view.stream = Some(start_stream(&node, view, &name, !connected));
                }
                _ => {}
            }
        }
        drop(node);
        let soon = views.values().any(|v| v.ending.is_some());
        let _ = desktops.wait_change(if soon { Duration::from_millis(20) } else { CHECK_EVERY });
    }
    for view in views.values() {
        if let Some(s) = &view.stream {
            s.stop();
        }
    }
}

fn computer_name(inner: &Inner, id: DeviceId) -> String {
    let st = inner.state();
    st.sessions
        .get(&id)
        .map(|s| s.name.clone())
        .or_else(|| st.paired.get(&id).map(|p| p.name.clone()))
        .unwrap_or_else(|| id.short())
}

/// Starts streaming `view`'s computer into it; a failure says why in the
/// window unless `quietly`.
fn start_stream(inner: &Arc<Inner>, view: &mut View, name: &str, quietly: bool) -> Stream {
    let settings = inner.settings().stream;
    let route = inner.state().sessions.get(&view.computer).filter(|s| s.phase == Phase::Connected).map(|s| s.route);
    let stream = Stream {
        settings,
        route,
        closer: Arc::default(),
        stopping: Arc::default(),
        finished: Arc::default(),
        hearing: Arc::new(Hearing::new(settings.sound)),
        turn: Arc::new(Turn::next(&view.turns)),
    };
    let this = stream.clone();
    let (inner, viewer, peer, name) = (inner.clone(), view.viewer.clone(), view.computer, name.to_owned());
    // A failure waits a little before the next try.
    view.retry_at = Some(Instant::now() + RETRY_AFTER);
    spawn("otherdesk-screen", move || {
        let result = watch(&inner, peer, &name, &viewer, &this);
        drop(inner);
        let version = match result {
            Err(crate::Error::Version(v)) => Some(v),
            result => {
                if !this.stopping.load(Ordering::SeqCst) && !(quietly && result.is_err()) {
                    let why = result.err().map_or_else(|| "the connection ended".to_owned(), |e| e.to_string());
                    viewer.status(&format!("Can't show {name}'s screen: {why}"));
                }
                None
            }
        };
        let _ = this.finished.set(version);
    });
    stream
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::Status;
    use crate::node::tests::status_of;
    use crate::node::tests::{pair, wait_for};
    use crate::node::{Node, NodeConfig};
    use crate::settings::Settings;
    use otherdesk_platform::{Frame, InputEvent, MemoryDesktops, MemoryScreens, MemoryViewer, MouseButton, Shortcut};

    #[test]
    fn fast_mouse_motion_keeps_its_distance_and_order_around_buttons_and_keys() {
        let (out, mut messages) = Outbox::channel();
        let motion = |dx, dy| Message::Input(InputEvent::MouseMove { dx, dy });
        let click = Message::Input(InputEvent::MouseButton { button: MouseButton::Left, pressed: true });
        let key = Message::Input(InputEvent::Key { usage: 0x1A, pressed: true });
        out.send(motion(1, 0)).unwrap();
        assert_eq!(messages.next(), Some(motion(1, 0)));
        for _ in 0..8000 {
            out.send(motion(-2, 3)).unwrap();
        }
        out.send(click.clone()).unwrap();
        out.send(motion(1, 3)).unwrap();
        out.send(motion(2, -3)).unwrap();
        out.send(key.clone()).unwrap();
        out.send(motion(4, 5)).unwrap();
        drop(out);
        assert_eq!(messages.collect::<Vec<_>>(), [motion(-16000, 24000), click, motion(3, 0), key, motion(4, 5)]);
    }

    fn position(x: u16) -> Message {
        Message::Input(InputEvent::MouseTo { x, y: u16::MAX - x })
    }

    #[test]
    fn outbox_keeps_only_the_last_hover_before_each_barrier() {
        let (out, mut messages) = Outbox::channel();
        out.send(position(0)).unwrap();
        assert_eq!(messages.next(), Some(position(0)));
        let barriers = [
            Message::Input(InputEvent::Key { usage: 4, pressed: true }),
            Message::Input(InputEvent::Key { usage: 4, pressed: false }),
            Message::Input(InputEvent::Wheel { dx: 0, dy: 120 }),
            Message::Input(InputEvent::Shortcut(Shortcut::TaskManager)),
            Message::Input(InputEvent::MouseMove { dx: 5, dy: 2 }),
            Message::ShowMonitor(1),
            Message::Visible(false),
            Message::Visible(true),
            Message::FrameDone { decode_us: 500, busy: false, feedback: None },
        ];
        let mut expected = vec![];
        for barrier in barriers {
            for x in 1..=8000 {
                out.send(position(x)).unwrap();
            }
            out.send(barrier.clone()).unwrap();
            expected.extend([position(8000), barrier]);
        }
        drop(out);
        assert_eq!(messages.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn outbox_drag_survives_edges_monitor_switches_and_partial_releases() {
        let (out, mut messages) = Outbox::channel();
        let button = |button, pressed| Message::Input(InputEvent::MouseButton { button, pressed });
        let press = button(MouseButton::Left, true);
        out.send(press.clone()).unwrap();
        assert_eq!(messages.next(), Some(press));
        let drag = [
            position(65534),
            position(65535),
            Message::ShowMonitor(2),
            position(0),
            position(1),
            button(MouseButton::Back, true),
            button(MouseButton::Left, false),
            Message::Visible(false),
            Message::Visible(true),
            position(2),
            position(3),
            button(MouseButton::Back, false),
        ];
        for msg in &drag {
            out.send(msg.clone()).unwrap();
        }
        out.send(position(4)).unwrap();
        out.send(position(5)).unwrap();
        drop(out);
        assert_eq!(messages.collect::<Vec<_>>(), drag.into_iter().chain([position(5)]).collect::<Vec<_>>());
    }

    #[test]
    fn outbox_relative_overflow_never_clips_or_double_counts_either_axis() {
        let (out, messages) = Outbox::channel();
        let motion = |dx, dy| Message::Input(InputEvent::MouseMove { dx, dy });
        let deltas = [motion(i32::MAX, 1), motion(1, i32::MIN), motion(2, -1)];
        for msg in &deltas {
            out.send(msg.clone()).unwrap();
        }
        drop(out);
        assert_eq!(messages.collect::<Vec<_>>(), deltas);
    }

    #[test]
    fn outbox_reports_only_peak_wait_of_surviving_input_since_last_read() {
        let (out, _messages) = Outbox::channel();
        let ms = Duration::from_millis(1);
        let start = Instant::now();
        let motion = Message::Input(InputEvent::MouseMove { dx: 3, dy: 0 });
        {
            let mut pending = out.pending.lock().unwrap();
            pending.push(Message::Ping, start, &out.ready).unwrap();
            pending.push(position(1), start, &out.ready).unwrap();
            pending.push(position(2), start + 10 * ms, &out.ready).unwrap();
            pending.pop(start + 12 * ms);
            pending.pop(start + 14 * ms);
        }
        assert_eq!(out.take_input_wait(), Some(4 * ms));
        assert_eq!(out.take_input_wait(), None);
        {
            let mut pending = out.pending.lock().unwrap();
            pending.push(motion.clone(), start + 20 * ms, &out.ready).unwrap();
            pending.push(motion, start + 25 * ms, &out.ready).unwrap();
            pending.push(position(3), start + 26 * ms, &out.ready).unwrap();
            pending.pop(start + 27 * ms);
            pending.pop(start + 28 * ms);
        }
        assert_eq!(out.take_input_wait(), Some(7 * ms));
    }

    #[test]
    fn input_after_asking_for_another_monitor_waits_until_it_shows() {
        let from = Arc::new(FromWatcher::default());
        // Nothing asked: nothing to wait for.
        let started = Instant::now();
        from.wait_for_monitor();
        assert!(started.elapsed() < Duration::from_millis(100));

        *from.monitor.lock().unwrap() = (Some(2), true);
        // Timed from here: on a busy computer the thread can start late.
        let started = Instant::now();
        let waiter = {
            let from = from.clone();
            std::thread::spawn(move || {
                from.wait_for_monitor();
                started.elapsed()
            })
        };
        std::thread::sleep(Duration::from_millis(150));
        // The stream takes the monitor asked for, and shows it.
        assert_eq!(from.monitor.lock().unwrap().0.take(), Some(2));
        from.monitor_switched();
        let waited = waiter.join().unwrap();
        assert!(waited >= Duration::from_millis(100) && waited < MONITOR_WAIT, "{waited:?}");

        // Another asked for while switching: still waits for that one.
        *from.monitor.lock().unwrap() = (Some(1), true);
        from.monitor_switched();
        assert!(from.monitor.lock().unwrap().1);
    }

    /// Keep concurrent localhost hosts isolated by the paired identity.
    pub(super) static SCREEN_PORTS: Mutex<Vec<(DeviceId, u16)>> = Mutex::new(Vec::new());

    fn node_with_screens(
        home: &std::path::Path,
        name: &str,
        screens: &(impl Screens + Clone + 'static),
        desktops: &MemoryDesktops,
    ) -> Node {
        let config = NodeConfig {
            name: name.into(),
            home: home.to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: Some(Arc::new(screens.clone())),
            desktops: Some(Box::new(desktops.clone())),
            mounter: None,
            updater: None,
        };
        Node::start(config, |_| {}).unwrap()
    }

    fn viewer_on(screens: &MemoryScreens, desktop: &DesktopId) -> Option<Arc<MemoryViewer>> {
        screens.viewers().into_iter().rev().find(|v| v.desktop.as_ref() == Some(desktop))
    }

    #[test]
    fn a_desktop_tied_to_a_computer_shows_its_screen() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (screens_a, screens_b) = (MemoryScreens::new(), MemoryScreens::new());
        let (desks_a, desks_b) = (MemoryDesktops::new(&["Main", "Laptop"]), MemoryDesktops::new(&["Main"]));
        let a = node_with_screens(ha.path(), "desk-a", &screens_a, &desks_a);
        let b = node_with_screens(hb.path(), "desk-b", &screens_b, &desks_b);
        pair(&a, &b);
        let blue = Frame::filled(64, 32, [255, 0, 0, 255]);
        screens_b.set_screen(blue.clone());

        let laptop = desks_a.id(1);
        a.set_desktop(&laptop, Some(b.id())).unwrap();
        wait_for("a window on that desktop", || viewer_on(&screens_a, &laptop).is_some());
        let viewer = viewer_on(&screens_a, &laptop).unwrap();
        assert!(viewer.title.contains("desk-b"));
        let tied = a.snapshot().desktops.into_iter().find(|d| d.id == laptop).unwrap();
        assert_eq!(tied.computer, Some(b.id()));
        // Nothing streams until the desktop shows.
        std::thread::sleep(Duration::from_millis(300));
        assert!(viewer.frame().is_none());
        assert!(b.snapshot().watched_by.is_empty());

        desks_a.switch_to(1);
        wait_for("B's screen on A", || viewer.frame() == Some(blue.clone()));
        assert_eq!(b.snapshot().watched_by, ["desk-a"]);
        let red = Frame::filled(64, 32, [0, 0, 255, 255]);
        screens_b.set_screen(red.clone());
        wait_for("the change to show", || viewer.frame() == Some(red.clone()));

        // The stream is measured on itself, about once a second: B answers
        // A's pings there. The window and A's snapshot both say so.
        let streaming = || a.snapshot().computers.into_iter().find(|c| c.id == b.id()).and_then(|c| c.streaming);
        wait_for("the stream measured", || {
            streaming().is_some_and(|s| s.latency.is_some()) && viewer.signal_shown().is_some_and(|s| s.bars > 0)
        });
        let measured = streaming().unwrap();
        assert_eq!(measured.picture.map(|(w, h, _)| (w, h)), Some((64, 32)));
        assert_eq!(measured.target_fps, Some(60));
        assert!(measured.in_flight.is_some());
        assert!(measured.interval_p95.is_some() && measured.interval_p99.is_some());
        assert!(measured.decode_p95.is_some() && measured.queue_p95.is_some());
        assert!(measured.present_p95.is_none(), "memory viewer has no Present timing");
        let signal = viewer.signal_shown().unwrap();
        assert!(signal.words.ends_with(" connection"), "{signal:?}");
        assert!(signal.detail.contains("Mbit/s") && signal.detail.contains("fps"), "{signal:?}");

        // Mouse and keyboard on the window reach B.
        let click = [
            InputEvent::MouseTo { x: 100, y: 65535 },
            InputEvent::MouseMove { dx: -17, dy: 42 },
            InputEvent::MouseButton { button: MouseButton::Left, pressed: true },
            InputEvent::MouseButton { button: MouseButton::Left, pressed: false },
            InputEvent::Key { usage: 0xE1, pressed: true },
            InputEvent::Text("Ç".into()),
        ];
        for event in click.clone() {
            assert!(viewer.input(event));
        }
        wait_for("the input on B", || screens_b.injected() == click);

        // Opening the choice of monitors brings a thumbnail of each, small.
        assert!(viewer.ask_thumbnails(Some((16, 16))));
        wait_for("a thumbnail", || viewer.thumbnails().first().is_some_and(|t| t.is_some()));
        let thumb = viewer.thumbnails()[0].clone().unwrap();
        assert_eq!((thumb.width, thumb.height), (16, 8));
        assert_eq!(&thumb.bgra[..4], &[0, 0, 255, 255]);
        assert!(viewer.ask_thumbnails(None));

        // Untying it ends the stream (no linger) and the window, and B lets
        // go of the Shift still held.
        a.set_desktop(&laptop, None).unwrap();
        wait_for("B to stop sending", || b.snapshot().watched_by.is_empty());
        wait_for("the stream's numbers gone", || streaming().is_none() && viewer.signal_shown().is_none());
        wait_for("Shift let go of", || {
            screens_b.injected().last() == Some(&InputEvent::Key { usage: 0xE1, pressed: false })
        });
        assert!(!viewer.input(InputEvent::MouseTo { x: 0, y: 0 }), "the window no longer sends input");
    }

    #[test]
    fn the_screen_host_shows_the_screen_while_its_otherdesk_is_gone() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (screens_a, screens_b, screens_host) = (MemoryScreens::new(), MemoryScreens::new(), MemoryScreens::new());
        let (desks_a, desks_b) = (MemoryDesktops::new(&["Main", "Laptop"]), MemoryDesktops::new(&["Main"]));
        let a = node_with_screens(ha.path(), "desk-a", &screens_a, &desks_a);
        let b = node_with_screens(hb.path(), "desk-b", &screens_b, &desks_b);
        pair(&a, &b);
        let b_id = b.id();
        // B's person signs out: its Otherdesk goes, its screen host stays.
        b.shutdown();
        drop(b);
        wait_for("A to lose B", || status_of(&a, b_id) == Some(Status::Paired));
        let host = Node::start_screen_host(NodeConfig {
            name: "desk-b".into(),
            home: hb.path().to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: Some(Arc::new(screens_host.clone())),
            desktops: None,
            mounter: None,
            updater: None,
        })
        .unwrap();
        SCREEN_PORTS.lock().unwrap().push((b_id, host.port()));
        let green = Frame::filled(64, 32, [0, 255, 0, 255]);
        screens_host.set_screen(green.clone());

        let laptop = desks_a.id(1);
        a.set_desktop(&laptop, Some(b_id)).unwrap();
        desks_a.switch_to(1);
        wait_for("a window on that desktop", || viewer_on(&screens_a, &laptop).is_some());
        let viewer = viewer_on(&screens_a, &laptop).unwrap();
        wait_for("B's screen, from its host", || viewer.frame() == Some(green.clone()));
        wait_for("the host's shortcuts", || viewer.offered_shortcuts() == [Shortcut::Lock]);
        let key = InputEvent::Key { usage: 0x04, pressed: true };
        assert!(viewer.input(key.clone()));
        wait_for("the key on the host", || screens_host.injected() == [key.clone()]);
        host.shutdown();
    }

    #[test]
    fn the_watchers_stream_settings_reach_the_other_computer() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (screens_a, screens_b) = (MemoryScreens::new(), MemoryScreens::new());
        let (desks_a, desks_b) = (MemoryDesktops::new(&["Main", "Laptop"]), MemoryDesktops::new(&["Main"]));
        let a = node_with_screens(ha.path(), "desk-a", &screens_a, &desks_a);
        let b = node_with_screens(hb.path(), "desk-b", &screens_b, &desks_b);
        pair(&a, &b);
        screens_b.set_screen(Frame::filled(64, 32, [255, 0, 0, 255]));
        let saver = StreamSettings {
            quality: StreamQuality::Saver,
            adaptive: Adaptive::Off,
            in_flight: 1,
            codec: None,
            match_resolution: false,
            sound: true,
            overlay: false,
            ..StreamSettings::default()
        };
        a.set_settings(Settings { stream: saver, ..a.settings() }).unwrap();

        let laptop = desks_a.id(1);
        a.set_desktop(&laptop, Some(b.id())).unwrap();
        desks_a.switch_to(1);
        let (saver_options, _) = video_for(StreamQuality::Saver, &[VideoCodec::H264]);
        wait_for("B to encode as A asked", || screens_b.encoders().last() == Some(&saver_options[0]));
        assert_eq!(screens_b.matched(), vec![], "B's display mode was changed though A didn't ask");

        // A change restarts the stream with the new choice.
        a.set_settings(Settings { stream: StreamSettings::default(), ..a.settings() }).unwrap();
        let (max_options, _) = video_for(StreamQuality::Max, &[VideoCodec::H264]);
        wait_for("B to encode as A now asks", || screens_b.encoders().last() == Some(&max_options[0]));
        // A's screen size, unknown here: as big as the protocol says.
        assert_eq!(screens_b.matched(), vec![(u32::from(u16::MAX), u32::from(u16::MAX))]);
    }

    #[test]
    fn a_lost_picture_requests_one_keyframe_without_another_credit_or_queue_pressure() {
        struct LostPicture(AtomicBool);
        impl Viewer for LostPicture {
            fn show(&self, _: Frame) {}
            fn status(&self, _: &str) {}
            fn set_input(&self, _: Option<otherdesk_platform::InputSink>) {}
            fn present(&self, _: Frame, done: Box<dyn FnOnce(bool) + Send>) {
                done(false);
            }
            fn take_keyframe_request(&self) -> bool {
                self.0.swap(false, Ordering::SeqCst)
            }
        }
        let viewer: Arc<dyn Viewer> = Arc::new(LostPicture(AtomicBool::new(true)));
        let (out, messages) = Outbox::channel();
        let mut meter = StreamMeter::new(Instant::now());
        for busy in [false, true] {
            let frame = VideoFrame::Cpu(Frame::new(16, 16));
            present(&viewer, frame, VideoCodec::H264, Instant::now(), &mut meter, &out, None);
            assert_eq!(meter.display_busy(), busy);
        }
        drop(out);
        assert_eq!(messages.collect::<Vec<_>>(), [Message::Keyframe]);
    }

    mod stalled_decoder {
        use super::*;
        use otherdesk_platform::{InputInjector, Result as PlatformResult};

        #[derive(Clone)]
        struct StaticScreens(MemoryScreens, bool);
        struct Raw(VideoFormat);
        struct Stalled(bool, u32);

        impl Encoder for Raw {
            fn encode(&mut self, frame: &Frame, _: bool) -> PlatformResult<Vec<u8>> {
                Ok(frame.bgra.clone())
            }
            fn format(&self) -> VideoFormat {
                self.0
            }
        }
        impl Decoder for Stalled {
            fn decode(&mut self, data: &[u8], _: u32, _: u32) -> PlatformResult<Option<Frame>> {
                self.1 += 1;
                if data == [0] || (self.0 && self.1 > REFINE) { Err(PlatformError::Unsupported) } else { Ok(None) }
            }
        }
        impl Screens for StaticScreens {
            fn capture(&self, monitor: Option<usize>) -> PlatformResult<Box<dyn Capture>> {
                self.0.capture(monitor)
            }
            fn encoder(&self, _: u32, _: u32, options: &VideoOptions) -> PlatformResult<Box<dyn Encoder>> {
                Ok(Box::new(Raw(options.format)))
            }
            fn decoder(&self, format: VideoFormat) -> PlatformResult<Box<dyn Decoder>> {
                if format.full_chroma { Ok(Box::new(Stalled(self.1, 0))) } else { self.0.decoder(format) }
            }
            fn viewer(&self, title: &str, desktop: Option<&DesktopId>) -> PlatformResult<Arc<dyn Viewer>> {
                self.0.viewer(title, desktop)
            }
            fn injector(&self) -> PlatformResult<Box<dyn InputInjector>> {
                self.0.injector()
            }
        }

        #[test]
        fn a_new_nominal_rate_or_known_engine_resets_buffered_packets_and_decoder_errors() {
            let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let watcher = StaticScreens(MemoryScreens::new(), false);
            let desks = MemoryDesktops::new(&["Main", "Laptop"]);
            let a = node_with_screens(ha.path(), "desk-a", &watcher, &desks);
            let host = crate::identity::Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            SCREEN_PORTS.lock().unwrap().push((host.id, addr.port()));
            a.0.state().paired.insert(host.id, host.name.clone()).unwrap();
            a.0.state().paired.remember_addr(&host.id, addr).unwrap();
            a.set_desktop(&desks.id(1), Some(host.id)).unwrap();
            desks.switch_to(1);
            listener.set_nonblocking(true).unwrap();
            let mut accepted = None;
            wait_for("connection to test decoder", || {
                accepted = listener.accept().ok();
                accepted.is_some()
            });
            let (tcp, _) = accepted.unwrap();
            tcp.set_nonblocking(false).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut ch = secure::accept(tcp, &host).unwrap();
            let hello =
                Message::Hello { version: PROTOCOL_VERSION, name: host.name, trusted: true, port: 1, app: None };
            write_message(&mut ch.writer, &hello).unwrap();
            assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Watch { .. }));
            write_message(&mut ch.writer, &Message::ScreenReady(1)).unwrap();
            let format = VideoFormat { codec: VideoCodec::H264, full_chroma: true };
            // 1 buffers a packet, 0 returns an error and reopens the decoder.
            use Engine::{Hardware, Software, Unknown};
            for (nominal, target, encoder, packets, failed) in [
                (60, 60, Software, &[1, 1, 1][..], false),
                (90, 60, Software, &[1, 1, 1], false),
                (90, 45, Software, &[1], true),
                (90, 45, Unknown, &[], false),
                (90, 45, Hardware, &[1, 1, 1], false),
                (90, 45, Unknown, &[1], true),
                (90, 45, Hardware, &[1], true),
                (60, 45, Software, &[0], false),
                (90, 45, Software, &[0], false),
                (90, 30, Software, &[0], true),
                (90, 30, Hardware, &[1, 0], false),
                (90, 30, Hardware, &[0], true),
            ] {
                let report =
                    StreamReport { encoder, codec_fps: Some(nominal), target_fps: Some(target), ..Default::default() };
                write_update(&mut ch.writer, &ScreenUpdate::Report(report)).unwrap();
                for &packet in packets {
                    let video =
                        ScreenUpdate::Video { width: 16, height: 16, keyframe: true, format, data: vec![packet] };
                    write_update(&mut ch.writer, &video).unwrap();
                    loop {
                        if let Message::FrameDone { feedback, .. } = read_message(&mut ch.reader).unwrap() {
                            assert_eq!(feedback.unwrap().failed, failed, "{nominal}/{target}: {packet}");
                            break;
                        }
                    }
                }
            }
        }

        #[test]
        fn a_static_screen_recovers_when_the_decoder_never_returns_a_picture() {
            for error_on_last in [false, true] {
                let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
                let watcher = StaticScreens(MemoryScreens::new(), error_on_last);
                let host = StaticScreens(MemoryScreens::new(), false);
                let desks = MemoryDesktops::new(&["Main", "Laptop"]);
                let a = node_with_screens(ha.path(), "desk-a", &watcher, &desks);
                let b = node_with_screens(hb.path(), "desk-b", &host, &MemoryDesktops::new(&["Main"]));
                pair(&a, &b);
                let image = Frame::filled(64, 32, [12, 23, 34, 255]);
                host.0.set_screen(image.clone());
                let laptop = desks.id(1);
                a.set_desktop(&laptop, Some(b.id())).unwrap();
                desks.switch_to(1);
                wait_for("fallback on a static desktop", || {
                    viewer_on(&watcher.0, &laptop).is_some_and(|v| v.frame().as_ref() == Some(&image))
                });
                wait_for("decoder failure reported", || {
                    a.0.state().streams.get(&b.id()).is_some_and(|r| r.fallback == Some("decoder failed"))
                });
            }
        }
    }

    #[test]
    fn a_restarted_encoder_does_not_label_its_first_output_as_a_delayed_delta() {
        let mut refs = References::default();
        let frame = Frame::new(16, 16);
        let delta = Submission { motion: true, cost: Duration::from_millis(5), ..Default::default() };
        refs.submitted(delta, false, true, true, Some(&frame));
        assert!(refs.pending && refs.previous.is_some());
        refs.submitted(delta, true, true, true, Some(&frame));
        assert!(!refs.pending && refs.previous.is_none());
        refs.submitted(delta, false, false, true, None);
        assert_eq!(refs.inputs.pop_front(), Some(Submission { key: true, motion: false, ..delta }));
        assert_eq!(refs.inputs.pop_front(), Some(delta));
        assert!(refs.inputs.is_empty());
    }

    #[test]
    fn each_quality_asks_for_full_color_first_and_ends_with_what_always_works() {
        for quality in [StreamQuality::Max, StreamQuality::Balanced, StreamQuality::Saver] {
            let (options, fps) = video_for(quality, &[VideoCodec::Hevc]);
            let formats: Vec<_> = options.iter().map(|o| (o.format.codec, o.format.full_chroma)).collect();
            assert_eq!(
                formats,
                [
                    (VideoCodec::Hevc, true),
                    (VideoCodec::H264, true),
                    (VideoCodec::Hevc, false),
                    (VideoCodec::H264, false),
                    (VideoCodec::H264, false),
                ]
            );
            assert_eq!(options.last(), Some(&VideoOptions::default()));
            assert!(options.iter().all(|o| o.still_qp <= 20));
            assert!(fps >= 30);
        }
        let (options, _) = video_for(StreamQuality::Lossless, &[VideoCodec::H264, VideoCodec::Lossless]);
        assert_eq!(options[0].format.codec, VideoCodec::Lossless);
        assert_eq!(options[1..], video_for(StreamQuality::Max, &[VideoCodec::H264]).0);
        // A watcher that can't decode it gets the sharpest video instead.
        assert_eq!(video_for(StreamQuality::Lossless, &[]).0, video_for(StreamQuality::Max, &[]).0);
        let qp = |q| match video_for(q, &[]).0[0].rate {
            Rate::Quality { qp } => qp,
            Rate::Bitrate(_) => panic!("a fixed bitrate"),
        };
        assert!(qp(StreamQuality::Max) < qp(StreamQuality::Balanced));
        assert!(qp(StreamQuality::Balanced) < qp(StreamQuality::Saver));
    }

    #[test]
    fn otherdesk_can_make_a_desktop_for_a_computer_and_remove_it() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (screens_a, screens_b) = (MemoryScreens::new(), MemoryScreens::new());
        let (desks_a, desks_b) = (MemoryDesktops::new(&["Main"]), MemoryDesktops::new(&["Main"]));
        let a = node_with_screens(ha.path(), "desk-a", &screens_a, &desks_a);
        let b = node_with_screens(hb.path(), "desk-b", &screens_b, &desks_b);
        assert!(a.snapshot().can_make_desktops);
        pair(&a, &b);

        let made = a.make_desktop(b.id()).unwrap();
        assert_eq!(desks_a.names(), ["Main", "desk-b"]);
        wait_for("the new desktop in the list", || {
            a.snapshot().desktops.iter().any(|d| d.id == made && d.name == "desk-b" && d.computer == Some(b.id()))
        });
        wait_for("a window on it", || viewer_on(&screens_a, &made).is_some());

        a.remove_desktop(&made).unwrap();
        assert_eq!(desks_a.names(), ["Main"]);
        assert!(a.settings().desktops.is_empty());
        wait_for("it to leave the list", || a.snapshot().desktops.len() == 1);
    }

    #[test]
    fn a_computer_can_keep_its_screen_to_itself() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (screens_a, screens_b) = (MemoryScreens::new(), MemoryScreens::new());
        let (desks_a, desks_b) = (MemoryDesktops::new(&["Main", "Laptop"]), MemoryDesktops::new(&["Main"]));
        let a = node_with_screens(ha.path(), "desk-a", &screens_a, &desks_a);
        let b = node_with_screens(hb.path(), "desk-b", &screens_b, &desks_b);
        pair(&a, &b);
        screens_b.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));
        b.set_settings(Settings { share_screen: false, ..Settings::default() }).unwrap();

        a.set_desktop(&desks_a.id(1), Some(b.id())).unwrap();
        desks_a.switch_to(1);
        wait_for("the refusal", || {
            viewer_on(&screens_a, &desks_a.id(1)).is_some_and(|v| v.status_text().contains("doesn't share"))
        });
        assert!(viewer_on(&screens_a, &desks_a.id(1)).unwrap().frame().is_none());
    }

    /// 100 ms of a tone, loud enough to be sent.
    fn tone() -> Vec<f32> {
        (0..otherdesk_platform::sound_samples(100)).map(|i| ((i / 2) as f32 * 0.06).sin() * 0.5).collect()
    }

    #[test]
    fn the_other_computers_sound_plays_while_its_screen_shows_and_is_wanted() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (screens_a, screens_b) = (MemoryScreens::new(), MemoryScreens::new());
        let (desks_a, desks_b) = (MemoryDesktops::new(&["Main", "Laptop"]), MemoryDesktops::new(&["Main"]));
        let a = node_with_screens(ha.path(), "desk-a", &screens_a, &desks_a);
        let b = node_with_screens(hb.path(), "desk-b", &screens_b, &desks_b);
        pair(&a, &b);
        screens_b.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));

        let laptop = desks_a.id(1);
        a.set_desktop(&laptop, Some(b.id())).unwrap();
        desks_a.switch_to(1);
        wait_for("a window on that desktop", || viewer_on(&screens_a, &laptop).is_some());
        let viewer = viewer_on(&screens_a, &laptop).unwrap();
        wait_for("the window to offer B's sound", || viewer.sound_shown() == Some(true));
        wait_for("B to capture its sound", || screens_b.capturing_sound());
        wait_for("B's sound here", || {
            screens_b.play_sound(&tone());
            screens_a.heard().iter().any(|s| s.abs() > 0.1)
        });

        // Muted from the window: B stops capturing, and it is kept.
        assert!(viewer.choose_sound(false));
        wait_for("B to stop capturing", || !screens_b.capturing_sound());
        assert!(!a.settings().stream.sound);
        wait_for("the window to show it muted", || viewer.sound_shown() == Some(false));
        let heard = screens_a.heard().len();
        screens_b.play_sound(&tone());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(screens_a.heard().len(), heard, "heard while muted");

        // On again from the settings, then not while another desktop shows.
        a.set_settings(Settings { stream: StreamSettings { sound: true, ..a.settings().stream }, ..a.settings() })
            .unwrap();
        wait_for("B to capture again", || screens_b.capturing_sound());
        wait_for("the window to show it on", || viewer.sound_shown() == Some(true));
        desks_a.switch_to(0);
        wait_for("B to stop while its desktop is hidden", || !screens_b.capturing_sound());
        desks_a.switch_to(1);
        wait_for("B to capture once it shows again", || screens_b.capturing_sound());

        // B keeps its sound to itself: the window offers none.
        b.set_settings(Settings { share_sound: false, ..b.settings() }).unwrap();
        wait_for("the window to stop offering sound", || viewer.sound_shown().is_none());
        wait_for("B to stop capturing", || !screens_b.capturing_sound());
    }

    #[test]
    fn the_stream_starts_new_chains_for_the_software_trial_and_its_rollback() {
        use otherdesk_platform::{InputInjector, Result as PlatformResult};

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Path {
            Poll,
            OneBehind,
            Unavailable,
            Readback,
            RollbackFails,
        }
        #[derive(Clone)]
        struct SlowScreens(Path, Arc<Mutex<Vec<Acceleration>>>);
        struct Moving {
            frame: Frame,
            gpu: bool,
        }
        impl Capture for Moving {
            fn next(&mut self, _: Duration) -> PlatformResult<bool> {
                self.frame.bgra[0] = self.frame.bgra[0].wrapping_add(1);
                Ok(true)
            }
            fn size(&self) -> Option<(u32, u32)> {
                Some((self.frame.width, self.frame.height))
            }
            fn frame(&self) -> Option<&Frame> {
                (!self.gpu).then_some(&self.frame)
            }
            fn set_gpu(&mut self, enabled: bool) {
                self.gpu = enabled;
            }
            fn texture(&mut self, _: u32, _: u32) -> Option<VideoFrame> {
                self.gpu.then(|| VideoFrame::Cpu(self.frame.clone()))
            }
            fn cpu_frame(&mut self) -> Option<&Frame> {
                if self.gpu {
                    std::thread::sleep(Duration::from_millis(40));
                }
                Some(&self.frame)
            }
        }
        struct SlowEncoder {
            path: Path,
            generation: u8,
            delayed: Option<Vec<u8>>,
            polls: u8,
            since: Instant,
            submitted: u8,
            produced: bool,
        }

        impl Encoder for SlowEncoder {
            fn engine(&self) -> Engine {
                match (self.generation, self.produced) {
                    (2 | 4, _) => Engine::Software,
                    (_, false) => Engine::Unknown,
                    (_, true) => Engine::Hardware,
                }
            }
            fn accepts_texture(&self) -> bool {
                self.path == Path::Readback && self.generation != 2
            }
            fn set_qp(&mut self, _: u8) -> bool {
                self.generation != 2
            }
            fn encode(&mut self, frame: &Frame, key: bool) -> PlatformResult<Vec<u8>> {
                self.submitted += 1;
                // Only a new instance produces an independent picture.
                assert_eq!(key, self.submitted == 1);
                let packet = vec![self.generation, u8::from(key), frame.bgra[0]];
                if self.path == Path::RollbackFails && self.generation == 3 {
                    return Ok(Vec::new()); // still Unknown, pending will fail
                }
                if self.engine() == Engine::Software {
                    if self.path == Path::Poll && !key {
                        return Err(PlatformError::Unsupported);
                    }
                    if self.path == Path::OneBehind && self.submitted == 15 {
                        return Ok(Vec::new()); // fail in pending, after promotion
                    }
                    let slow = self.path == Path::RollbackFails && self.generation == 2;
                    std::thread::sleep(Duration::from_millis(if slow { 38 } else { 1 }));
                    return Ok(packet);
                }
                if self.generation == 1 {
                    std::thread::sleep(Duration::from_millis(if self.path == Path::Poll { 9 } else { 22 }));
                }
                if self.path == Path::Poll {
                    self.polls = 0;
                    self.since = Instant::now();
                    assert!(self.delayed.replace(packet).is_none());
                    return Ok(Vec::new());
                }
                let data =
                    if self.path == Path::Readback { packet } else { self.delayed.replace(packet).unwrap_or_default() };
                self.produced |= !data.is_empty();
                Ok(data)
            }
            fn pending(&mut self) -> PlatformResult<Vec<u8>> {
                if self.generation == 2 || (self.path == Path::RollbackFails && self.generation == 3) {
                    return Err(PlatformError::Unsupported);
                }
                if self.path != Path::Poll {
                    return Ok(Vec::new());
                }
                self.polls += 1;
                // Eight polls take 16 ms. On a busy computer they can take
                // longer than a stream waits for any encoder.
                if self.polls <= 8 && self.since.elapsed() < Duration::from_millis(40) {
                    return Ok(Vec::new());
                }
                self.produced = true;
                Ok(self.delayed.take().unwrap())
            }
        }

        impl Screens for SlowScreens {
            fn capture(&self, _: Option<usize>) -> PlatformResult<Box<dyn Capture>> {
                let frame = if self.0 == Path::Poll { Frame::new(256, 128) } else { Frame::new(64, 32) };
                Ok(Box::new(Moving { frame, gpu: false }))
            }
            fn encoder(&self, _: u32, _: u32, _: &VideoOptions) -> PlatformResult<Box<dyn Encoder>> {
                unreachable!()
            }
            fn encoder_with(
                &self,
                _: u32,
                _: u32,
                _: &VideoOptions,
                acceleration: Acceleration,
                _: u32,
            ) -> PlatformResult<Box<dyn Encoder>> {
                let mut calls = self.1.lock().unwrap();
                calls.push(acceleration);
                if acceleration == Acceleration::Disabled && self.0 == Path::Unavailable {
                    return Err(PlatformError::Unsupported);
                }
                Ok(Box::new(SlowEncoder {
                    path: self.0,
                    generation: calls.len() as u8,
                    delayed: None,
                    polls: 0,
                    since: Instant::now(),
                    submitted: 0,
                    produced: false,
                }))
            }
            fn decoder(&self, _: VideoFormat) -> PlatformResult<Box<dyn Decoder>> {
                Err(PlatformError::Unsupported)
            }
            fn viewer(&self, _: &str, _: Option<&DesktopId>) -> PlatformResult<Arc<dyn Viewer>> {
                Err(PlatformError::Unsupported)
            }
            fn injector(&self) -> PlatformResult<Box<dyn InputInjector>> {
                Err(PlatformError::Unsupported)
            }
        }

        for path in [Path::Poll, Path::OneBehind, Path::Unavailable, Path::Readback, Path::RollbackFails] {
            check(path);
        }

        fn check(path: Path) {
            let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let screens = SlowScreens(path, Default::default());
            let a = node_with_screens(ha.path(), "desk-a", &screens, &MemoryDesktops::new(&["Main"]));
            let b = crate::node::tests::node(hb.path(), "desk-b");
            pair(&a, &b);
            let tcp = TcpStream::connect(crate::node::tests::addr(&a)).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut ch = secure::connect(tcp, &b.0.me).unwrap();
            assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { trusted: true, .. }));
            let request = Message::Watch {
                width: 256,
                height: 128,
                quality: StreamQuality::Max,
                in_flight: 1,
                codecs: vec![VideoCodec::H264],
                match_screen: false,
                sound: Some(false),
                places: false,
                adaptive: Some(Adaptive::Motion),
                tuning: Some(StreamTuning { profile: otherdesk_proto::StreamProfile::Smooth, ..Default::default() }),
            };
            write_message(&mut ch.writer, &request).unwrap();
            assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::ScreenReady(_)));
            let mut chains = Vec::new();
            let mut reported = Engine::Unknown;
            let mut counts = [0; 4];
            let mut last = 0;
            for _ in 0..34 {
                let mut update = read_update(&mut ch.reader).unwrap();
                while !matches!(update, ScreenUpdate::Video { .. }) {
                    assert!(!matches!(update, ScreenUpdate::Idle));
                    if let ScreenUpdate::Report(r) = update {
                        reported = r.encoder;
                    }
                    update = read_update(&mut ch.reader).unwrap();
                }
                let ScreenUpdate::Video { format, keyframe, data, .. } = update else { unreachable!() };
                assert_eq!(format, VideoFormat::default());
                assert_eq!(data[1], u8::from(keyframe));
                assert_eq!(reported, if matches!(data[0], 2 | 4) { Engine::Software } else { Engine::Hardware });
                counts[data[0] as usize - 1] += 1;
                if keyframe {
                    chains.push(data[0]);
                } else {
                    assert_eq!(chains.last(), Some(&data[0]));
                    assert_eq!(data[2], last + 1, "{path:?} dropped an input within a generation");
                }
                last = data[2];
                let feedback =
                    keyframe.then_some(FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() });
                write_message(&mut ch.writer, &Message::FrameDone { decode_us: 500, busy: false, feedback }).unwrap();
            }
            let calls = screens.1.lock().unwrap();
            if path == Path::Unavailable {
                assert_eq!(chains, [1]);
                assert_eq!(counts, [34, 0, 0, 0]);
                assert_eq!(*calls, [Acceleration::Auto, Acceleration::Disabled]);
            } else if path == Path::RollbackFails {
                assert_eq!(chains, [1, 2, 4]);
                assert_eq!(counts, [13, 13, 0, 8]);
                assert_eq!(
                    *calls,
                    [Acceleration::Auto, Acceleration::Disabled, Acceleration::Auto, Acceleration::Disabled]
                );
            } else {
                assert_eq!(chains, [1, 2, 3], "{path:?} {counts:?}");
                assert_eq!(
                    counts[1],
                    match path {
                        Path::Poll => 1,
                        Path::OneBehind => 14,
                        _ => 13,
                    }
                );
                assert_eq!(*calls, [Acceleration::Auto, Acceleration::Disabled, Acceleration::Auto]);
            }
        }
    }

    #[test]
    fn feedback_stream_keeps_audio_independent_and_recovers_from_lost_references() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        let mut frame = Frame::new(512, 256);
        for (i, row) in frame.bgra.as_chunks_mut::<2048>().0.iter_mut().enumerate() {
            row.fill(i as u8);
        }
        screens.set_screen(frame.clone());
        let a = node_with_screens(ha.path(), "desk-a", &screens, &MemoryDesktops::new(&["Main"]));
        let b = crate::node::tests::node(hb.path(), "desk-b");
        pair(&a, &b);
        let dial = || {
            let tcp = TcpStream::connect(crate::node::tests::addr(&a)).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut ch = secure::connect(tcp, &b.0.me).unwrap();
            assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { trusted: true, .. }));
            ch
        };
        let mut ch = dial();
        write_message(
            &mut ch.writer,
            &Message::Watch {
                width: 512,
                height: 256,
                quality: StreamQuality::Max,
                in_flight: 1,
                codecs: vec![VideoCodec::H264],
                match_screen: false,
                sound: Some(true),
                places: false,
                adaptive: Some(Adaptive::Detail),
                tuning: Some(StreamTuning::default()),
            },
        )
        .unwrap();
        let Message::ScreenReady(serial) = read_message(&mut ch.reader).unwrap() else { panic!("no feedback") };
        write_message(&mut ch.writer, &Message::Visible(true)).unwrap();
        let mut audio = dial();
        write_message(&mut audio.writer, &Message::Listen(serial)).unwrap();
        wait_for("a separate sound channel", || a.0.state().audio_links.is_empty() && screens.capturing_sound());
        let until = |ch: &mut Channel, wanted: fn(&ScreenUpdate) -> bool| {
            let start = Instant::now();
            loop {
                assert!(start.elapsed() < Duration::from_secs(4), "expected stream packet");
                let u = read_update(&mut ch.reader).unwrap();
                if wanted(&u) {
                    break u;
                }
            }
        };
        until(&mut ch, |u| matches!(u, ScreenUpdate::Video { .. }));
        // Hold the only video credit. Sound still plays and returns to
        // the screen channel if its own socket is closed.
        screens.play_sound(&tone());
        assert!(matches!(read_update(&mut audio.reader).unwrap(), ScreenUpdate::Audio(_)));
        audio.writer.shutdown();
        drop(audio);
        std::thread::sleep(Duration::from_millis(60));
        screens.play_sound(&tone());
        until(&mut ch, |u| matches!(u, ScreenUpdate::Audio(_)));
        let mut next = frame.clone();
        next.bgra.rotate_left(512 * 4 * 5);
        screens.set_screen(next.clone());
        std::thread::sleep(Duration::from_millis(30));
        let credit = Message::FrameDone {
            decode_us: 500,
            busy: false,
            feedback: Some(FrameFeedback { scroll_base: true, ..Default::default() }),
        };
        write_message(&mut ch.writer, &credit).unwrap();
        let picture = |u: &ScreenUpdate| matches!(u, ScreenUpdate::Video { .. } | ScreenUpdate::Scroll(_));
        let ScreenUpdate::Scroll(data) = until(&mut ch, picture) else { panic!("expected a scroll") };
        assert!(scroll::apply(&frame, &data).unwrap() == next);
        write_message(&mut ch.writer, &credit).unwrap();
        let ScreenUpdate::Scroll(strip) = until(&mut ch, picture) else { panic!("expected a refinement") };
        assert!(strip.len() <= 48 * 1024);
        write_message(&mut ch.writer, &Message::Keyframe).unwrap();
        write_message(&mut ch.writer, &credit).unwrap();
        assert!(matches!(until(&mut ch, picture), ScreenUpdate::Video { keyframe: true, .. }));
    }

    #[test]
    fn the_connections_numbers_stay_on_the_screen_as_chosen() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (screens_a, screens_b) = (MemoryScreens::new(), MemoryScreens::new());
        let (desks_a, desks_b) = (MemoryDesktops::new(&["Main", "Laptop"]), MemoryDesktops::new(&["Main"]));
        let a = node_with_screens(ha.path(), "desk-a", &screens_a, &desks_a);
        let b = node_with_screens(hb.path(), "desk-b", &screens_b, &desks_b);
        pair(&a, &b);

        let laptop = desks_a.id(1);
        a.set_desktop(&laptop, Some(b.id())).unwrap();
        wait_for("a window on that desktop", || viewer_on(&screens_a, &laptop).is_some());
        let viewer = viewer_on(&screens_a, &laptop).unwrap();
        assert!(!viewer.signal_pinned(), "kept on the screen before it was asked");

        // On from the settings.
        let on = StreamSettings { overlay: true, ..a.settings().stream };
        a.set_settings(Settings { stream: on, ..a.settings() }).unwrap();
        wait_for("the window to keep them on the screen", || viewer.signal_pinned());

        // Off from the window's button: kept, and not undone.
        assert!(viewer.choose_pin(false));
        wait_for("the choice to be kept", || !a.settings().stream.overlay);
        std::thread::sleep(Duration::from_millis(600));
        assert!(!viewer.signal_pinned(), "the window's choice was undone");
        assert_eq!(a.settings().stream.adaptive, Adaptive::Detail);
    }

    #[test]
    fn a_protocol_15_host_without_a_main_session_shows_incompatibility_and_never_receives_watch() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        let desks = MemoryDesktops::new(&["Main", "Laptop"]);
        let a = node_with_screens(ha.path(), "desk-a", &screens, &desks);
        let old = crate::identity::Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        let id = old.id;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        SCREEN_PORTS.lock().unwrap().push((id, addr.port()));
        a.0.state().paired.insert(id, old.name.clone()).unwrap();
        a.0.state().paired.remember_addr(&id, addr).unwrap();
        let host = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut ch = secure::accept(tcp, &old).unwrap();
            let hello =
                Message::Hello { version: 15, name: old.name, trusted: true, port: 1, app: Some("0.4.0".into()) };
            write_message(&mut ch.writer, &hello).unwrap();
            assert!(read_message(&mut ch.reader).is_err());
        });
        let laptop = desks.id(1);
        a.set_desktop(&laptop, Some(id)).unwrap();
        wait_for("offline before the quiet probe", || {
            viewer_on(&screens, &laptop).is_some_and(|v| v.status_text().contains("isn't connected"))
        });
        desks.switch_to(1);
        wait_for("version mismatch instead of offline", || {
            viewer_on(&screens, &laptop)
                .is_some_and(|v| v.status_text().contains("incompatible Otherdesk (protocol 15)"))
        });
        host.join().unwrap();
        wait_for("offline again when the next probe gets no answer", || {
            viewer_on(&screens, &laptop).is_some_and(|v| v.status_text().contains("isn't connected"))
        });
    }

    #[test]
    fn a_protocol_15_watcher_is_refused_before_capture() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        screens.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));
        let a = node_with_screens(ha.path(), "desk-a", &screens, &MemoryDesktops::new(&["Main"]));
        let b = crate::node::tests::node(hb.path(), "desk-b");
        pair(&a, &b);
        let tcp = TcpStream::connect(crate::node::tests::addr(&a)).unwrap();
        let mut ch = secure::connect(tcp, &b.0.me).unwrap();
        let watch = Message::Watch {
            width: 1920,
            height: 1080,
            quality: StreamQuality::Max,
            in_flight: 3,
            codecs: vec![VideoCodec::Lossless],
            match_screen: false,
            sound: None,
            places: false,
            adaptive: None,
            tuning: None,
        };
        write_message(&mut ch.writer, &watch).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        let Message::ScreenError(why) = read_message(&mut ch.reader).unwrap() else { panic!("not refused") };
        assert!(why.contains("incompatible") && why.contains(&PROTOCOL_VERSION.to_string()));
        assert!(screens.encoders().is_empty());
        assert!(!screens.capturing_sound());
    }

    #[test]
    fn a_computer_that_is_not_paired_cannot_watch() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        screens.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));
        let a = node_with_screens(ha.path(), "desk-a", &screens, &MemoryDesktops::new(&["Main"]));
        let b = crate::node::tests::node(hb.path(), "desk-b");
        let tcp = TcpStream::connect(crate::node::tests::addr(&a)).unwrap();
        let mut ch = secure::connect(tcp, &b.0.me).unwrap();
        let watch = Message::Watch {
            width: 1920,
            height: 1080,
            quality: StreamQuality::Max,
            in_flight: 2,
            codecs: vec![VideoCodec::H264],
            match_screen: true,
            sound: None,
            places: false,
            adaptive: None,
            tuning: Some(StreamTuning::default()),
        };
        write_message(&mut ch.writer, &watch).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::ScreenError(_)));
    }

    /// Runs [`stream`] on its own, without nodes, for a watcher that answers
    /// each picture as soon as it comes. The updates come out of the
    /// receiver; dropping it ends the stream.
    fn streamed(
        screens: Arc<dyn Screens>,
        request: Request,
        feedback: FrameFeedback,
    ) -> (Arc<FromWatcher>, mpsc::Receiver<ScreenUpdate>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let home = tempfile::tempdir().unwrap();
        let id = |name: &str| crate::identity::Identity::load_or_create(&home.path().join(name), name.into()).unwrap();
        let (host, watcher) = (id("host"), id("watcher"));
        let accept = std::thread::spawn(move || secure::accept(server, &host).unwrap());
        let mut watching = secure::connect(client, &watcher).unwrap();
        let host = accept.join().unwrap();

        let fps = policy::ceiling(&request, None).0;
        let flow = Flow::new(request.adaptive.unwrap(), request.in_flight, fps).keep_rate(policy::fixed(&request));
        let from =
            Arc::new(FromWatcher { keyframe: AtomicBool::new(true), flow: Mutex::new(flow), ..Default::default() });
        let (updates, received) = mpsc::channel();
        let answers = from.clone();
        std::thread::spawn(move || {
            while let Ok(update) = read_update(&mut watching.reader) {
                if matches!(update, ScreenUpdate::Video { .. } | ScreenUpdate::Scroll(_)) {
                    answers.credits().ack(Duration::from_micros(500), Some(feedback));
                    answers.flow().ack(Instant::now(), Duration::from_micros(500), false);
                    answers.wake.notify_one();
                }
                if updates.send(update).is_err() {
                    break;
                }
            }
            answers.done.store(true, Ordering::SeqCst);
        });
        let sender = from.clone();
        std::thread::spawn(move || {
            let capture = screens.capture(None).unwrap();
            let _ = stream(&*screens, capture, &ToWatcher(Mutex::new(host.writer)), &sender, &request);
        });
        (from, received)
    }

    /// A screen in memory sent as Lossless really makes it, or as "video"
    /// that is only marked as such.
    struct CodedScreens(MemoryScreens);

    impl Screens for CodedScreens {
        fn capture(&self, monitor: Option<usize>) -> otherdesk_platform::Result<Box<dyn Capture>> {
            self.0.capture(monitor)
        }
        fn encoder(&self, w: u32, h: u32, options: &VideoOptions) -> otherdesk_platform::Result<Box<dyn Encoder>> {
            struct Lossy(VideoFormat);
            impl Encoder for Lossy {
                fn encode(&mut self, _: &Frame, _: bool) -> otherdesk_platform::Result<Vec<u8>> {
                    Ok(vec![1; 200])
                }
                fn set_qp(&mut self, _: u8) -> bool {
                    true
                }
                fn format(&self) -> VideoFormat {
                    self.0
                }
            }
            let _ = self.0.encoder(w, h, options)?;
            Ok(match options.format.codec {
                VideoCodec::Lossless => Box::new(otherdesk_platform::LosslessEncoder::new(w, h)),
                _ => Box::new(Lossy(options.format)),
            })
        }
        fn decoder(&self, format: VideoFormat) -> otherdesk_platform::Result<Box<dyn Decoder>> {
            self.0.decoder(format)
        }
        fn viewer(&self, title: &str, desktop: Option<&DesktopId>) -> otherdesk_platform::Result<Arc<dyn Viewer>> {
            self.0.viewer(title, desktop)
        }
        fn injector(&self) -> otherdesk_platform::Result<Box<dyn otherdesk_platform::InputInjector>> {
            self.0.injector()
        }
    }

    fn request(quality: StreamQuality, fps: otherdesk_proto::FrameRate) -> Request {
        Request {
            most: (1920, 1080),
            quality,
            in_flight: 2,
            codecs: vec![VideoCodec::Lossless, VideoCodec::H264],
            match_screen: false,
            sound: None,
            places: false,
            adaptive: Some(if quality == StreamQuality::Max { Adaptive::Detail } else { Adaptive::Off }),
            tuning: Some(StreamTuning { fps, ..Default::default() }),
        }
    }

    #[test]
    fn lossless_stays_lossless_however_often_the_screen_changes_and_rests() {
        use otherdesk_proto::FrameRate;
        for fps in [FrameRate::Auto, FrameRate::Fps60] {
            let screens = MemoryScreens::new();
            let mut frame = Frame::filled(64, 64, [0, 0, 0, 255]);
            screens.set_screen(frame.clone());
            let (_from, updates) = streamed(
                Arc::new(CodedScreens(screens.clone())),
                request(StreamQuality::Lossless, fps),
                FrameFeedback::default(),
            );
            let mut decoder = otherdesk_platform::LosslessDecoder::new();
            for change in 0..24u8 {
                loop {
                    // Long: a busy computer can stand still for seconds.
                    let update = updates.recv_timeout(Duration::from_secs(10));
                    match update.unwrap_or_else(|e| panic!("{fps:?}: no picture of change {change}: {e}")) {
                        ScreenUpdate::Video { width, height, format, data, .. } => {
                            assert_eq!(format.codec, VideoCodec::Lossless, "after {change} changes");
                            let shown = decoder.decode(&data, width.into(), height.into()).unwrap().unwrap();
                            if shown == frame {
                                break;
                            }
                        }
                        ScreenUpdate::Report(r) => assert_eq!(r.fallback, None),
                        _ => {}
                    }
                }
                // Long enough to sharpen lossy video three times.
                std::thread::sleep(Duration::from_millis(80));
                frame = Frame::filled(64, 64, [change + 1, 0, 0, 255]);
                screens.set_screen(frame.clone());
            }
            assert_eq!(screens.encoders().len(), 1, "the encoder was replaced");
        }
    }

    #[test]
    fn a_fixed_rate_keeps_the_exact_picture_a_scroll_left() {
        let screens = MemoryScreens::new();
        let mut before = Frame::new(512, 256);
        for (i, row) in before.bgra.as_chunks_mut::<2048>().0.iter_mut().enumerate() {
            row.fill(i as u8);
        }
        screens.set_screen(before.clone());
        let can_copy = FrameFeedback { scroll_base: true, ..Default::default() };
        let (_from, updates) = streamed(
            Arc::new(CodedScreens(screens.clone())),
            request(StreamQuality::Max, otherdesk_proto::FrameRate::Fps60),
            can_copy,
        );
        // Sharpened, then only repeats.
        let still = Instant::now();
        while still.elapsed() < Duration::from_millis(400) {
            updates.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        let mut after = before.clone();
        after.bgra.rotate_left(2048 * 5);
        screens.set_screen(after.clone());
        // The watcher's picture is lossy where the copy can't mend it.
        let mut shown = before.clone();
        shown.bgra[2048 * 100] ^= 1;
        // Counted, not timed, so how busy this computer is doesn't matter:
        // a second's worth of slots, each with its picture.
        let mut slots = 0;
        while slots < 60 {
            match updates.recv_timeout(Duration::from_secs(3)).expect("a picture in every slot") {
                ScreenUpdate::Scroll(packet) => {
                    shown = scroll::apply(&shown, &packet).unwrap();
                    slots += 1;
                }
                ScreenUpdate::Video { .. } if slots > 0 => panic!("lossy video {slots} pictures after the scroll"),
                _ => {}
            }
        }
        assert!(shown == after, "the picture isn't exact");
    }

    /// A computer with nothing else to do, whose time passes only as this
    /// is waited on: how busy the one running the test is doesn't count.
    #[derive(Clone)]
    struct Simulated(Arc<Mutex<Instant>>);

    impl Simulated {
        fn pass(&self, time: Duration) {
            *self.0.lock().unwrap() += time;
        }
    }

    impl timing::Clock for Simulated {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
        /// As late as Windows' precise timer usually wakes a thread.
        fn pause(&self, time: Duration) {
            self.pass(time + Duration::from_micros(300));
        }
    }

    /// A still screen whose own wait, like DXGI's, counts whole
    /// milliseconds and wakes only on a 15.6 ms system timer tick.
    struct CoarseStill(Frame, Simulated);

    impl Capture for CoarseStill {
        fn next(&mut self, timeout: Duration) -> otherdesk_platform::Result<bool> {
            let tick = Duration::from_micros(15_625);
            let ms = Duration::from_millis(timeout.as_millis() as u64);
            // Only looking takes a moment too.
            let look = Duration::from_micros(50);
            self.1.pass(look + tick * ms.as_nanos().div_ceil(tick.as_nanos()) as u32);
            Ok(false)
        }
        fn frame(&self) -> Option<&Frame> {
            Some(&self.0)
        }
    }

    /// `home`'s screen host, as the Otherdesk service runs it beside the
    /// person's Otherdesk.
    fn screen_host(home: &std::path::Path, screens: &MemoryScreens) -> Node {
        Node::start_screen_host(NodeConfig {
            name: "host".into(),
            home: home.to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: Some(Arc::new(screens.clone())),
            desktops: None,
            mounter: None,
            updater: None,
        })
        .unwrap()
    }

    /// Asks `host` for its screen as `me`, on a connection that only the
    /// test, or `host`, ends.
    fn dial_screen(host: &Node, me: &Node, screen: (u16, u16)) -> Channel {
        let tcp = TcpStream::connect(crate::node::tests::addr(host)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut ch = secure::connect(tcp, &me.0.me).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { trusted: true, .. }));
        let watch = Message::Watch {
            width: screen.0,
            height: screen.1,
            quality: StreamQuality::Max,
            in_flight: 2,
            codecs: vec![VideoCodec::H264],
            match_screen: true,
            sound: Some(true),
            places: false,
            adaptive: Some(Adaptive::Detail),
            tuning: Some(StreamTuning::default()),
        };
        write_message(&mut ch.writer, &watch).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::ScreenReady(_)));
        ch
    }

    #[test]
    fn a_live_stream_and_its_input_end_once_access_is_taken_back() {
        for from_service in [false, true] {
            for unpair in [false, true] {
                let what = format!("from_service={from_service} unpair={unpair}");
                let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
                let (screens_app, screens_host) = (MemoryScreens::new(), MemoryScreens::new());
                let app = node_with_screens(ha.path(), "host", &screens_app, &MemoryDesktops::new(&["Main"]));
                let watcher = crate::node::tests::node(hb.path(), "watcher");
                pair(&app, &watcher);
                let service = from_service.then(|| screen_host(ha.path(), &screens_host));
                let (host, screens) = if let Some(s) = &service { (s, &screens_host) } else { (&app, &screens_app) };
                screens.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));

                // It keeps its connection open and goes on sending input,
                // whatever it hears.
                let mut ch = dial_screen(host, &watcher, (1920, 1080));
                let key = |pressed| InputEvent::Key { usage: 0xE1, pressed };
                write_message(&mut ch.writer, &Message::Input(key(true))).unwrap();
                wait_for("input before", || screens.injected() == [key(true)]);
                // Not cut off while nothing changes.
                std::thread::sleep(Duration::from_millis(700));
                assert_eq!(host.snapshot().watched_by.len(), 1, "{what}");

                if unpair {
                    app.unpair(watcher.id()).unwrap();
                } else {
                    app.set_settings(Settings { share_screen: false, ..app.settings() }).unwrap();
                }
                let changed = Instant::now();
                let mut x = 0;
                let mut push = |ch: &mut Channel| {
                    x += 1;
                    let _ = write_message(&mut ch.writer, &Message::Input(InputEvent::MouseTo { x, y: 0 }));
                };
                while !host.snapshot().watched_by.is_empty() || screens.injected().last() != Some(&key(false)) {
                    assert!(changed.elapsed() < Duration::from_secs(3), "{what}: still streaming");
                    push(&mut ch);
                    std::thread::sleep(Duration::from_millis(5));
                }
                let replayed = screens.injected().len();
                for _ in 0..30 {
                    push(&mut ch);
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(screens.injected().len(), replayed, "{what}: input after the end");
                if let Some(s) = service {
                    s.shutdown();
                }
            }
        }
    }

    #[test]
    fn the_screen_host_stops_sound_live_and_outlasts_files_it_cannot_read() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        let app = node_with_screens(ha.path(), "host", &MemoryScreens::new(), &MemoryDesktops::new(&["Main"]));
        let watcher = crate::node::tests::node(hb.path(), "watcher");
        pair(&app, &watcher);
        let host = screen_host(ha.path(), &screens);
        screens.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));
        let mut ch = dial_screen(&host, &watcher, (1920, 1080));
        wait_for("its sound captured", || screens.capturing_sound());

        app.set_settings(Settings { share_sound: false, ..app.settings() }).unwrap();
        let changed = Instant::now();
        wait_for("its sound to stop", || !screens.capturing_sound());
        assert!(changed.elapsed() < Duration::from_secs(3), "{:?}", changed.elapsed());
        app.set_settings(Settings { share_sound: true, ..app.settings() }).unwrap();
        wait_for("its sound again", || screens.capturing_sound());

        // Half written, say: what was known before stands.
        let files = ["paired.json", "settings.json"].map(|f| ha.path().join(f));
        let kept = files.each_ref().map(|f| std::fs::read(f).unwrap());
        for f in &files {
            std::fs::write(f, b"{").unwrap();
        }
        std::thread::sleep(Duration::from_millis(1200));
        for (f, bytes) in files.iter().zip(kept) {
            std::fs::write(f, bytes).unwrap();
        }
        let key = InputEvent::Key { usage: 4, pressed: true };
        write_message(&mut ch.writer, &Message::Input(key.clone())).unwrap();
        wait_for("input still replayed", || screens.injected() == [key.clone()]);
        assert_eq!(host.snapshot().watched_by.len(), 1);
        assert!(screens.capturing_sound());
        host.shutdown();
    }

    #[test]
    fn a_stream_gets_the_display_mode_once_the_one_before_lets_go_of_it() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        let host = node_with_screens(ha.path(), "host", &screens, &MemoryDesktops::new(&["Main"]));
        let watcher = crate::node::tests::node(hb.path(), "watcher");
        pair(&host, &watcher);
        screens.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));
        let before = dial_screen(&host, &watcher, (1920, 1080));
        wait_for("the first to choose the mode", || screens.matched() == [(1920, 1080)]);
        let _after = dial_screen(&host, &watcher, (1920, 1200));
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(screens.matched(), [(1920, 1080)], "two held the mode at once");
        before.writer.shutdown();
        wait_for("the second to choose the mode", || screens.matched() == [(1920, 1080), (1920, 1200)]);
    }

    #[test]
    fn a_restarted_stream_keeps_its_window_when_the_one_before_ends_late() {
        /// Its first decoder can be held for a while in the middle of a
        /// picture, as a stream slow to see that it should end.
        #[derive(Clone)]
        struct Slow(MemoryScreens, Arc<Hold>);
        #[derive(Default)]
        struct Hold {
            made: AtomicBool,
            next: Mutex<Option<Duration>>,
            held: AtomicBool,
            over: AtomicBool,
        }
        struct Held(Box<dyn Decoder>, Arc<Hold>);
        impl Decoder for Held {
            fn decode(&mut self, data: &[u8], w: u32, h: u32) -> otherdesk_platform::Result<Option<Frame>> {
                let hold = self.1.next.lock().unwrap().take();
                if let Some(time) = hold {
                    self.1.held.store(true, Ordering::SeqCst);
                    std::thread::sleep(time);
                    self.1.over.store(true, Ordering::SeqCst);
                }
                self.0.decode(data, w, h)
            }
        }
        impl Screens for Slow {
            fn capture(&self, monitor: Option<usize>) -> otherdesk_platform::Result<Box<dyn Capture>> {
                self.0.capture(monitor)
            }
            fn encoder(&self, w: u32, h: u32, o: &VideoOptions) -> otherdesk_platform::Result<Box<dyn Encoder>> {
                self.0.encoder(w, h, o)
            }
            fn decoder(&self, format: VideoFormat) -> otherdesk_platform::Result<Box<dyn Decoder>> {
                let decoder = self.0.decoder(format)?;
                Ok(if self.1.made.swap(true, Ordering::SeqCst) {
                    decoder
                } else {
                    Box::new(Held(decoder, self.1.clone()))
                })
            }
            fn viewer(&self, title: &str, d: Option<&DesktopId>) -> otherdesk_platform::Result<Arc<dyn Viewer>> {
                self.0.viewer(title, d)
            }
            fn injector(&self) -> otherdesk_platform::Result<Box<dyn InputInjector>> {
                self.0.injector()
            }
        }
        // Within the time the next stream waits, and beyond it.
        let check = |time: Duration| {
            let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (slow, screens_b) = (Slow(MemoryScreens::new(), Arc::default()), MemoryScreens::new());
            let desks = MemoryDesktops::new(&["Main", "Laptop"]);
            let a = node_with_screens(ha.path(), "desk-a", &slow, &desks);
            let b = node_with_screens(hb.path(), "desk-b", &screens_b, &MemoryDesktops::new(&["Main"]));
            pair(&a, &b);
            screens_b.set_screen(Frame::filled(8, 8, [1, 0, 0, 255]));
            let laptop = desks.id(1);
            a.set_desktop(&laptop, Some(b.id())).unwrap();
            desks.switch_to(1);
            wait_for("a picture", || viewer_on(&slow.0, &laptop).is_some_and(|v| v.frame().is_some()));
            let viewer = viewer_on(&slow.0, &laptop).unwrap();

            *slow.1.next.lock().unwrap() = Some(time);
            screens_b.set_screen(Frame::filled(8, 8, [2, 0, 0, 255]));
            wait_for("the first stream held", || slow.1.held.load(Ordering::SeqCst));
            let stream = StreamSettings { in_flight: 1, ..a.settings().stream };
            a.set_settings(Settings { stream, ..a.settings() }).unwrap();
            let last = Frame::filled(8, 8, [3, 0, 0, 255]);
            screens_b.set_screen(last.clone());
            wait_for("the first stream over", || slow.1.over.load(Ordering::SeqCst));
            wait_for("the second stream's picture", || viewer.frame() == Some(last.clone()));
            // What the first one had left to do is long done.
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(viewer.frame(), Some(last), "{time:?}: an old picture");
            assert!(viewer.sound_shown().is_some(), "{time:?}: no sound button");
            assert!(viewer.ask_thumbnails(None), "{time:?}: no monitors to pick");
            let key = InputEvent::Key { usage: 4, pressed: true };
            assert!(viewer.input(key.clone()), "{time:?}: the window sends no input");
            wait_for("the input there", || screens_b.injected().contains(&key));
        };
        std::thread::scope(|scope| {
            for time in [Duration::from_millis(900), END_WAIT + Duration::from_millis(900)] {
                scope.spawn(move || check(time));
            }
        });
    }

    #[test]
    fn a_ping_waits_behind_the_picture_being_sent_and_input_does_not() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        let host = node_with_screens(ha.path(), "host", &screens, &MemoryDesktops::new(&["Main"]));
        let watcher = crate::node::tests::node(hb.path(), "watcher");
        pair(&host, &watcher);
        // More than the connection holds while the watcher reads nothing,
        // like a link too slow for it.
        screens.set_screen(Frame::new(3840, 2160));
        let mut ch = dial_screen(&host, &watcher, (3840, 2160));
        std::thread::sleep(Duration::from_millis(500));
        write_message(&mut ch.writer, &Message::Ping).unwrap();
        let key = InputEvent::Key { usage: 4, pressed: true };
        write_message(&mut ch.writer, &Message::Input(key.clone())).unwrap();
        let sent = Instant::now();
        wait_for("input during the picture", || screens.injected() == [key.clone()]);
        assert!(sent.elapsed() < Duration::from_secs(2), "{:?}", sent.elapsed());

        // The answer comes, once the picture has.
        let mut pictures = 0;
        loop {
            match read_update(&mut ch.reader).unwrap() {
                ScreenUpdate::Video { .. } => pictures += 1,
                ScreenUpdate::Pong => break,
                _ => {}
            }
        }
        assert!(pictures > 0, "answered ahead of the picture being sent");
    }

    #[test]
    fn a_picture_bigger_than_any_screen_ends_the_stream_undecoded() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let desks = MemoryDesktops::new(&["Main", "Laptop"]);
        let a = node_with_screens(ha.path(), "desk-a", &MemoryScreens::new(), &desks);
        let host = crate::identity::Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        SCREEN_PORTS.lock().unwrap().push((host.id, addr.port()));
        a.0.state().paired.insert(host.id, host.name.clone()).unwrap();
        a.0.state().paired.remember_addr(&host.id, addr).unwrap();
        a.set_desktop(&desks.id(1), Some(host.id)).unwrap();
        desks.switch_to(1);
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ch = secure::accept(tcp, &host).unwrap();
        let hello = Message::Hello { version: PROTOCOL_VERSION, name: host.name, trusted: true, port: 1, app: None };
        write_message(&mut ch.writer, &hello).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Watch { .. }));
        write_message(&mut ch.writer, &Message::ScreenReady(1)).unwrap();
        let format = VideoFormat::default();
        let video = ScreenUpdate::Video { width: 65_535, height: 65_535, keyframe: true, format, data: vec![1] };
        write_update(&mut ch.writer, &video).unwrap();
        while let Ok(message) = read_message(&mut ch.reader) {
            assert!(!matches!(message, Message::FrameDone { .. }), "it was given to a decoder");
        }
    }

    #[test]
    fn a_thumbnail_is_no_bigger_than_any_asked_for() {
        let png = |w, h| encode_thumbnail(&Frame::new(w, h)).unwrap();
        assert!(decode_thumbnail(&png(THUMBNAIL_MOST.0, THUMBNAIL_MOST.1)).is_some());
        assert!(decode_thumbnail(&png(THUMBNAIL_MOST.0 + 1, 8)).is_none());
        assert!(decode_thumbnail(&png(8, THUMBNAIL_MOST.1 + 1)).is_none());
    }

    #[test]
    fn a_fixed_rate_keeps_its_slots_on_a_coarse_capture_timer() {
        use timing::Clock;
        for fps in [30u32, 60, 90, 120] {
            let begin = Instant::now();
            let clock = Simulated(Arc::new(Mutex::new(begin)));
            let mut capture = CoarseStill(Frame::filled(8, 8, [0, 0, 0, 255]), clock.clone());
            let gap = Duration::from_secs(1) / fps;
            let mut pace = timing::Pacer::new(begin);
            let (mut slots, mut late) = (0, Duration::ZERO);
            while clock.now() - begin < Duration::from_secs(10) {
                let slot_end = pace.deadline() + gap;
                assert!(!next_by(&mut capture, slot_end, &clock).unwrap());
                let end = clock.now();
                late = late.max(end.saturating_duration_since(slot_end));
                pace.due(fixed_next(slot_end, end, gap));
                slots += 1;
            }
            let rate = f64::from(slots) / (clock.now() - begin).as_secs_f64();
            assert!(rate > f64::from(fps) * 0.99, "{fps} fps: {rate:.1} slots a second, {late:?} late at most");
            assert!(late < Duration::from_millis(1), "{fps} fps: a slot ended {late:?} late");
        }
    }
}
