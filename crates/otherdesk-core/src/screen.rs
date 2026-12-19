//! Screen sharing. A virtual desktop tied to a paired computer holds a
//! full-screen window showing that computer's screen; while the desktop is
//! showing (and a little after, so switching back is instant) the window
//! streams video from it over a connection of its own.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use otherdesk_platform::{
    Capture, Decoder, DesktopId, Desktops, Encoder, Frame, InputEvent, Monitor, PlatformError, PointerShape, Rate,
    SOUND_FRAME, ScreenArea, Screens, Signal, SoundCapture, SoundDecoder, SoundEncoder, SoundPlayer, VideoCodec,
    VideoFormat, VideoOptions, Viewer, enlarge_to_fit, video_size,
};
use otherdesk_proto::{
    Message, PROTOCOL_VERSION, SCREEN_PORT, ScreenUpdate, StreamQuality, read_message, read_update, write_message,
    write_update,
};

use crate::identity::DeviceId;
use crate::internet::Target;
use crate::node::{
    CONNECT_TIMEOUT, DesktopView, HANDSHAKE_TIMEOUT, IDLE_TIMEOUT, Inner, Phase, Route, WAKING_FOR, spawn,
};
use crate::quality::{Latency, StreamMeter, Streaming, megabits, millis};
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
/// The biggest thumbnail a watcher may ask for, and accept.
const THUMBNAIL_MOST: (u32, u32) = (640, 400);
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
    shown: AtomicU64,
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
}

impl FromWatcher {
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
    if write_message(&mut ch.writer, &Message::ScreenStart).is_err() {
        return;
    }
    let serial = inner.next_serial.fetch_add(1, Ordering::SeqCst);
    inner.state().watchers.push((serial, name));
    inner.changed();

    // The watching side sends its mouse and keyboard and asks for
    // keyframes; it ends the stream by closing the connection. Whatever it
    // still held down is let go of then, when the injector goes.
    let from = Arc::new(FromWatcher {
        keyframe: AtomicBool::new(true),
        sound: AtomicBool::new(request.sound == Some(true)),
        ..Default::default()
    });
    *from.area.lock().unwrap_or_else(|e| e.into_inner()) = capture.area();
    let mut injector = screens.injector().ok();
    let shortcuts = injector.as_ref().map(|i| i.shortcuts()).unwrap_or_default();
    // Started the first time the watcher asks; ends with the stream.
    let mut thumbnailer = false;
    let thumbnail_screens = screens.clone();
    let mut reader = ch.reader;
    let _ = reader.tcp().set_read_timeout(None);
    let _ = reader.tcp().set_write_timeout(Some(WRITE_TIMEOUT));
    let out = Arc::new(ToWatcher(Mutex::new(ch.writer)));
    {
        let (from, out) = (from.clone(), out.clone());
        spawn("otherdesk-screen-in", move || {
            let mut area = None;
            while let Ok(msg) = read_message(&mut reader) {
                match msg {
                    Message::Keyframe => from.keyframe.store(true, Ordering::SeqCst),
                    Message::ShowMonitor(i) => {
                        *from.monitor.lock().unwrap_or_else(|e| e.into_inner()) = (Some(usize::from(i)), true);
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
                        from.shown.fetch_add(1, Ordering::SeqCst);
                    }
                    // Behind whatever is being sent: that delay counts.
                    Message::Ping => {
                        let _ = out.put(&ScreenUpdate::Pong);
                    }
                    Message::Sound(on) => from.sound.store(on, Ordering::SeqCst),
                    Message::Input(event) => {
                        from.wait_for_monitor();
                        if let InputEvent::MouseTo { x, y } = event {
                            let mut trail = from.pointer.lock().unwrap_or_else(|e| e.into_inner());
                            if trail.len() == POINTER_TRAIL {
                                trail.pop_front();
                            }
                            trail.push_back((x, y));
                            *from.moved_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                        }
                        if let Some(injector) = &mut injector {
                            let now = *from.area.lock().unwrap_or_else(|e| e.into_inner());
                            if area != Some(now) {
                                injector.set_area(now);
                                area = Some(now);
                            }
                            // Refused now and then (a UAC prompt in front):
                            // the next event tries again.
                            if injector.inject(&event).is_err() {
                                *from.refused_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                            }
                        }
                    }
                    _ => {}
                }
            }
            drop(injector);
            from.done.store(true, Ordering::SeqCst);
        });
    }
    if out.put(&ScreenUpdate::Shortcuts(shortcuts)).is_ok() {
        // Only a watcher that knows of sound is offered it.
        if request.sound.is_some() {
            let (inner, screens, out, from) = (inner.clone(), screens.clone(), out.clone(), from.clone());
            spawn("otherdesk-sound", move || send_sound(&inner, &*screens, &out, &from));
        }
        let _ = stream(&*screens, capture, &out, &from, &request);
    }
    from.done.store(true, Ordering::SeqCst);
    out.0.lock().unwrap_or_else(|e| e.into_inner()).shutdown();

    inner.state().watchers.retain(|(s, _)| *s != serial);
    inner.changed();
}

fn stream(
    screens: &dyn Screens,
    mut capture: Box<dyn Capture>,
    out: &ToWatcher,
    from: &FromWatcher,
    request: &Request,
) -> crate::Result<()> {
    let (videos, fps) = video_for(request.quality, &request.codecs);
    let in_flight = u64::from(request.in_flight.clamp(1, MOST_IN_FLIGHT));
    // Pictures come no closer together than this.
    let gap = Duration::from_secs(1) / fps;
    let mut last_encoded = Instant::now() - gap;
    let mut encoder: Option<(Box<dyn Encoder>, u32, u32)> = None;
    let mut refine = 0;
    // The encoder is sharpening a still picture.
    let mut sharpening = false;
    let mut told: Option<String> = None;
    let mut last_sent = Instant::now();
    let mut pointer_told = None;
    let mut sent = 0u64;
    // The picture changed since it was last sent.
    let mut dirty = false;
    let mut trail = Vec::with_capacity(POINTER_TRAIL);
    let mut monitors_told = None;
    if request.match_screen {
        capture.match_screen(request.most);
    }
    while !from.done.load(Ordering::SeqCst) {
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
                *from.area.lock().unwrap_or_else(|e| e.into_inner()) = capture.area();
                from.keyframe.store(true, Ordering::SeqCst);
                dirty = true;
            }
            from.monitor_switched();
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
        let waiting = sent.saturating_sub(from.shown.load(Ordering::SeqCst)) >= in_flight;
        let early = gap.saturating_sub(last_encoded.elapsed());
        trail.clear();
        trail.extend(from.pointer.lock().unwrap_or_else(|e| e.into_inner()).iter().copied());
        capture.pointer_put_at(&trail);
        let timeout = match (waiting, refine > 0) {
            (true, _) => Duration::from_millis(2),
            // A change waits for its turn.
            _ if dirty => early.max(Duration::from_millis(1)),
            (false, true) => Duration::from_millis(33),
            (false, false) => Duration::from_millis(100),
        };
        let changed = capture.next(timeout)?;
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
            refine = REFINE;
        }
        let early = gap.saturating_sub(last_encoded.elapsed());
        let frame = match capture.frame() {
            Some(f) if told.is_none() && !waiting && early.is_zero() => f,
            _ => {
                if last_sent.elapsed() > IDLE_EVERY {
                    out.put(&ScreenUpdate::Idle)?;
                    last_sent = Instant::now();
                }
                continue;
            }
        };
        let mut key = from.keyframe.swap(false, Ordering::SeqCst);
        let still = if dirty {
            dirty = false;
            false
        } else if !key && refine > 0 {
            refine -= 1;
            true
        } else if !key {
            // Nothing to encode: pass on what the encoder finished late, or
            // show the connection is alive.
            let late = match &mut encoder {
                Some((e, _, _)) => e.pending()?,
                None => Vec::new(),
            };
            if let Some((e, w, h)) = &encoder
                && !late.is_empty()
            {
                send_video(out, *w, *h, false, e.format(), late)?;
                sent += 1;
                last_sent = Instant::now();
            } else if last_sent.elapsed() > IDLE_EVERY {
                out.put(&ScreenUpdate::Idle)?;
                last_sent = Instant::now();
            }
            continue;
        } else {
            // Asked for a keyframe of a picture that hasn't changed.
            sharpening
        };
        let (w, h) = video_size(frame.width, frame.height, Some(request.most));
        if encoder.as_ref().is_none_or(|(_, ew, eh)| (*ew, *eh) != (w, h)) {
            encoder = Some((make_encoder(screens, w, h, &videos)?, w, h));
            sharpening = false;
            key = true;
        }
        let (enc, _, _) = encoder.as_mut().expect("just made");
        if still != sharpening {
            enc.sharpen(still);
            sharpening = still;
        }
        last_encoded = Instant::now();
        let data = enc.encode(frame, key)?;
        if !data.is_empty() {
            send_video(out, w, h, key, enc.format(), data)?;
            sent += 1;
            last_sent = Instant::now();
        }
    }
    Ok(())
}

/// Takes thumbnails of every monitor while the watcher asks for them,
/// readying the ones that changed for [`stream`] to send, until the
/// stream ends.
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
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(bytes), png::Limits { bytes: most });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    if w > THUMBNAIL_MOST.0 || h > THUMBNAIL_MOST.1 {
        return None;
    }
    let pixels = &buf[..info.buffer_size()];
    let bgra: Vec<u8> = match info.color_type {
        png::ColorType::Rgb => pixels.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [b, g, r, 255]).collect(),
        png::ColorType::Rgba => pixels.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, _]| [b, g, r, 255]).collect(),
        _ => return None,
    };
    Some(Frame { width: w, height: h, bgra })
}

/// The first encoder of `videos` this computer can make.
fn make_encoder(screens: &dyn Screens, w: u32, h: u32, videos: &[VideoOptions]) -> crate::Result<Box<dyn Encoder>> {
    let mut error = None;
    for options in videos {
        match screens.encoder(w, h, options) {
            Ok(e) => return Ok(e),
            Err(e) => error = Some(e),
        }
    }
    Err(error.map_or(crate::Error::Protocol, Into::into))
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
fn send_sound(inner: &Inner, screens: &dyn Screens, out: &ToWatcher, from: &FromWatcher) {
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
            if out.put(&ScreenUpdate::Audio(packet)).is_err() {
                return;
            }
        }
    }
}

/// Shows `peer`'s screen in `viewer` until the connection ends or
/// `stopping` is set; `closer` gets the connection so another thread can
/// end it sooner. (Shutting a socket down from another thread doesn't
/// always work on Windows, but the other side sends something every
/// [`IDLE_EVERY`] at least, so `stopping` is seen soon after anyway.)
fn watch(
    inner: &Arc<Inner>,
    peer: DeviceId,
    name: &str,
    viewer: &dyn Viewer,
    closer: &Mutex<Option<TcpStream>>,
    stopping: &AtomicBool,
    hearing: &Arc<Hearing>,
) -> std::result::Result<(), String> {
    let screens = inner.screens.clone().ok_or("this computer can't show screens")?;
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
    let mut why = format!("{name} isn't connected");
    let mut opened = None;
    for (route, target, timeout) in tries {
        if stopping.load(Ordering::SeqCst) {
            return Ok(());
        }
        match open_stream(inner, peer, name, viewer, closer, (route, target, timeout), hearing) {
            Ok(ch) => {
                opened = Some(ch);
                break;
            }
            Err(e) => why = e,
        }
    }
    let mut ch = opened.ok_or(why)?;
    let text = |e: &dyn std::fmt::Display| e.to_string();
    ch.reader.tcp().set_read_timeout(Some(IDLE_TIMEOUT)).map_err(|e| text(&e))?;
    // Made for the format the pictures come in.
    let mut decoder: Option<(Box<dyn Decoder>, VideoFormat)> = None;

    // What we send goes through a thread of its own, so the window's
    // input never waits for the network.
    let (out, to_send) = mpsc::channel::<Message>();
    let mut writer = ch.writer;
    spawn("otherdesk-screen-out", move || {
        while let Ok(msg) = to_send.recv() {
            if write_message(&mut writer, &msg).is_err() {
                break;
            }
        }
        writer.shutdown();
    });
    let input = out.clone();
    viewer.set_input(Some(Arc::new(move |event| {
        let _ = input.send(Message::Input(event));
    })));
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
    let (choice, home) = (hearing.clone(), Arc::downgrade(inner));
    viewer.set_sound(Some(Arc::new(move |on| {
        // Kept for the next time, and for every computer's screen.
        if let Some(inner) = home.upgrade() {
            inner.set_stream_sound(on);
        }
        choice.wanted.store(on, Ordering::SeqCst);
        choice.ask();
    })));
    // The window stops sending input, offering monitors and sound, however
    // this ends.
    struct TakeInput<'a>(&'a dyn Viewer, &'a Hearing);
    impl Drop for TakeInput<'_> {
        fn drop(&mut self) {
            self.0.set_input(None);
            self.0.set_pick(None);
            self.0.set_thumbnails(None);
            self.0.set_sound(None);
            self.0.monitors(&[], 0);
            self.0.shortcuts(&[]);
            self.0.sound(None);
            self.0.signal(None);
            self.1.asking().1 = None;
        }
    }
    let _input = TakeInput(viewer, hearing);
    // What the stream carries, measured as it comes and forgotten when it
    // ends.
    struct Measured<'a>(&'a Inner, DeviceId);
    impl Drop for Measured<'_> {
        fn drop(&mut self) {
            if self.0.state().streams.remove(&self.1).is_some() {
                self.0.changed();
            }
        }
    }
    let _measured = Measured(inner, peer);
    let mut meter = StreamMeter::new(Instant::now());

    // The other computer's sound: whether it shares it, what the window
    // shows of it, and what plays it here, made when first heard.
    let mut shared = false;
    let mut sound_shown = None;
    let mut speakers: Option<(Box<dyn SoundPlayer>, SoundDecoder)> = None;
    let mut no_speakers = false;
    let mut showing = false;
    while !stopping.load(Ordering::SeqCst) {
        if meter.ping_due(Instant::now()) {
            let _ = out.send(Message::Ping);
        }
        let update = read_update(&mut ch.reader).map_err(|e| text(&e))?;
        meter.arrived(match &update {
            ScreenUpdate::Video { data, .. } => data.len(),
            ScreenUpdate::Audio(packet) => packet.len(),
            ScreenUpdate::Thumbnail { png, .. } => png.len(),
            _ => 0,
        });
        match update {
            ScreenUpdate::Video { width, height, format, data, .. } => {
                if decoder.as_ref().is_none_or(|(_, f)| *f != format) {
                    decoder = Some((screens.decoder(format).map_err(|e| text(&e))?, format));
                }
                let (dec, _) = decoder.as_mut().expect("just made");
                let decoded = dec.decode(&data, u32::from(width), u32::from(height));
                let _ = out.send(Message::Shown);
                match decoded {
                    Ok(Some(frame)) => {
                        meter.shown(width, height, format.codec);
                        if !showing {
                            viewer.status("");
                            showing = true;
                        }
                        // A picture smaller than this screen is made to
                        // fit here, sharper than the window would.
                        let frame = match viewer.screen_size() {
                            Some(screen) => enlarge_to_fit(frame, screen),
                            None => frame,
                        };
                        viewer.show(frame);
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
            ScreenUpdate::Audio(packet) if shared && hearing.on() && !no_speakers => {
                if speakers.is_none() {
                    match screens
                        .speakers()
                        .map_err(|e| e.to_string())
                        .and_then(|player| Ok((player, SoundDecoder::new().map_err(|e| e.to_string())?)))
                    {
                        Ok(made) => speakers = Some(made),
                        Err(e) => {
                            eprintln!("otherdesk: can't play {name}'s sound: {e}");
                            no_speakers = true;
                        }
                    }
                }
                if let Some((player, decoder)) = &mut speakers
                    && let Ok(samples) = decoder.decode(&packet)
                {
                    player.play(samples);
                }
            }
            // Sent before the other computer heard it should stop.
            ScreenUpdate::Audio(_) => {}
            ScreenUpdate::Pong => {
                meter.trips.answered(Instant::now());
            }
        }
        if let Some(reading) = meter.reading(Instant::now()) {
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
        // Silent at once, and the speakers let go of.
        if !(shared && hearing.on()) {
            speakers = None;
        }
    }
    Ok(())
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
    /// What it was last asked for, and the way to ask it while streaming.
    asked: Mutex<(bool, Option<mpsc::Sender<Message>>)>,
}

impl Hearing {
    fn new(wanted: bool) -> Self {
        Hearing { wanted: AtomicBool::new(wanted), visible: AtomicBool::new(true), ..Default::default() }
    }

    fn on(&self) -> bool {
        self.wanted.load(Ordering::SeqCst) && self.visible.load(Ordering::SeqCst)
    }

    fn asking(&self) -> std::sync::MutexGuard<'_, (bool, Option<mpsc::Sender<Message>>)> {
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
pub(crate) fn screen_port() -> u16 {
    #[cfg(test)]
    if let Some(port) = tests::SCREEN_PORT_HERE.get() {
        return *port;
    }
    SCREEN_PORT
}

/// Connects to `peer` (`to`: how, which listener and how long to wait)
/// and asks for the screen: the connection, once the stream starts.
fn open_stream(
    inner: &Arc<Inner>,
    peer: DeviceId,
    name: &str,
    viewer: &dyn Viewer,
    closer: &Mutex<Option<TcpStream>>,
    to: (Route, Target, Duration),
    hearing: &Hearing,
) -> std::result::Result<Channel, String> {
    let screens = inner.screens.clone().ok_or("this computer can't show screens")?;
    let text = |e: &dyn std::fmt::Display| e.to_string();
    let (route, target, timeout) = to;
    let tcp = inner.open(peer, route, target, timeout).map_err(|e| text(&e))?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).map_err(|e| text(&e))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT)).map_err(|e| text(&e))?;
    *closer.lock().unwrap_or_else(|e| e.into_inner()) = Some(tcp.try_clone().map_err(|e| text(&e))?);
    let mut ch = secure::connect(tcp, &inner.me).map_err(|e| text(&e))?;
    if ch.remote != peer {
        return Err("a different computer answered".into());
    }
    let (width, height) = viewer.screen_size().unwrap_or((u32::MAX, u32::MAX));
    let size = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
    let wanted = inner.settings().stream;
    let mut codecs = screens.decoders();
    // The one chosen first; otherwise H.264, whose decoder shows each
    // picture as it arrives (Windows' HEVC one holds one back).
    let first = wanted.codec.unwrap_or(VideoCodec::H264);
    codecs.sort_by_key(|&c| c != first);
    let watch = Message::Watch {
        width: size(width),
        height: size(height),
        quality: wanted.quality,
        in_flight: wanted.in_flight,
        codecs,
        match_screen: wanted.match_resolution,
        sound: Some(hearing.on()),
        places: true,
    };
    hearing.asking().0 = hearing.on();
    write_message(&mut ch.writer, &watch).map_err(|e| text(&e))?;
    match read_message(&mut ch.reader).map_err(|e| text(&e))? {
        Message::Hello { version, .. } if version == PROTOCOL_VERSION => {}
        Message::Hello { .. } => return Err(format!("{name} runs an incompatible Otherdesk")),
        _ => return Err(format!("{name} answered something unexpected")),
    }
    match read_message(&mut ch.reader).map_err(|e| text(&e))? {
        Message::ScreenStart => {}
        Message::ScreenError(e) => return Err(e),
        _ => return Err(format!("{name} answered something unexpected")),
    }
    Ok(ch)
}

/// A desktop tied to a computer: its window, and the stream into it.
struct View {
    computer: DeviceId,
    viewer: Arc<dyn Viewer>,
    stream: Option<Stream>,
    /// When the desktop stopped showing.
    left_at: Option<Instant>,
    retry_at: Option<Instant>,
    told: String,
    /// Whether the window was last told to keep the connection's numbers
    /// on the screen: told again only when the setting changes, so a
    /// choice made in the window isn't undone before it is saved.
    pinned: Option<bool>,
    /// Since when, and when last, it was sent Wake-on-LAN packets while
    /// not connected.
    waking: Option<(Instant, Instant)>,
}

struct Stream {
    /// What it asked the other computer for.
    settings: StreamSettings,
    /// How the computer was connected when it started, if it was.
    route: Option<Route>,
    closer: Arc<Mutex<Option<TcpStream>>>,
    stopping: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    hearing: Arc<Hearing>,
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
                            left_at: None,
                            retry_at: None,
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
                view.left_at = Some(now);
            }
            if view.stream.as_ref().is_some_and(|s| s.finished.load(Ordering::SeqCst)) {
                view.stream = None;
                view.told.clear();
            }
            // Asked for another quality: start again, right away.
            if let Some(s) = view.stream.as_ref().filter(|s| s.settings.restarts_for(&stream_settings)) {
                s.stop();
                view.stream = None;
                view.retry_at = None;
            }
            // Over the internet, and connected on the local network now:
            // start again there, right away.
            let closer = matches!(route, Some(Route::Lan(_)));
            if let Some(s) = view.stream.as_ref().filter(|s| closer && s.route == Some(Route::Internet)) {
                s.stop();
                view.stream = None;
                view.retry_at = None;
            }
            if view.pinned != Some(stream_settings.overlay) {
                view.viewer.pin_signal(stream_settings.overlay);
                view.pinned = Some(stream_settings.overlay);
            }
            // Heard only while it shows, as the setting says now.
            if let Some(s) = &view.stream {
                s.hearing.visible.store(visible, Ordering::SeqCst);
                s.hearing.wanted.store(stream_settings.sound, Ordering::SeqCst);
                s.hearing.ask();
            }
            let lingering = view.left_at.is_some_and(|t| now - t < LINGER);
            // Not connected, it may still be there, asleep (woken while it
            // shows) or with nobody signed in (its screen host answers).
            if connected || !visible {
                view.waking = None;
            } else if can_wake && !away && view.waking.is_none_or(|(_, last)| now - last >= WAKE_EVERY) {
                let since = view.waking.map_or(now, |(since, _)| since);
                view.waking = Some((since, now));
                if let Err(e) = node.wake(view.computer) {
                    eprintln!("otherdesk: can't wake {name}: {e}");
                }
            }
            if !connected && view.stream.is_none() {
                view.status(match view.waking {
                    Some((since, _)) if now - since < WAKING_FOR => format!("Waking {name} up…"),
                    Some(_) => format!("{name} isn't connected, and didn't wake up"),
                    None if away => format!("{name} isn't connected. It can be woken up only from its own network"),
                    None => format!("{name} isn't connected"),
                });
            }
            match (&view.stream, (connected || known) && (visible || lingering)) {
                (Some(s), false) => {
                    s.stop();
                    view.stream = None;
                }
                (None, true) if visible && view.retry_at.is_none_or(|t| now >= t) => {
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
        let _ = desktops.wait_change(CHECK_EVERY);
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
    };
    let (closer, stopping, finished) = (stream.closer.clone(), stream.stopping.clone(), stream.finished.clone());
    let hearing = stream.hearing.clone();
    let (inner, viewer, peer, name) = (inner.clone(), view.viewer.clone(), view.computer, name.to_owned());
    // A failure waits a little before the next try.
    view.retry_at = Some(Instant::now() + RETRY_AFTER);
    spawn("otherdesk-screen", move || {
        let result = watch(&inner, peer, &name, &*viewer, &closer, &stopping, &hearing);
        drop(inner);
        if !stopping.load(Ordering::SeqCst) && !(quietly && result.is_err()) {
            let why = match result {
                Ok(()) => "the connection ended".to_owned(),
                Err(e) => e,
            };
            viewer.status(&format!("Can't show {name}'s screen: {why}"));
        }
        finished.store(true, Ordering::SeqCst);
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
    fn input_after_asking_for_another_monitor_waits_until_it_shows() {
        let from = Arc::new(FromWatcher::default());
        // Nothing asked: nothing to wait for.
        let started = Instant::now();
        from.wait_for_monitor();
        assert!(started.elapsed() < Duration::from_millis(100));

        *from.monitor.lock().unwrap() = (Some(2), true);
        let waiter = {
            let from = from.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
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

    /// Where the screen host of the test that starts one listens: watchers
    /// in every test try it first, and go on when another computer answers.
    pub(super) static SCREEN_PORT_HERE: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

    fn node_with_screens(
        home: &std::path::Path,
        name: &str,
        screens: &MemoryScreens,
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
        let signal = viewer.signal_shown().unwrap();
        assert!(signal.words.ends_with(" connection"), "{signal:?}");
        assert!(signal.detail.contains("Mbit/s") && signal.detail.contains("fps"), "{signal:?}");

        // Mouse and keyboard on the window reach B.
        let click = [
            InputEvent::MouseTo { x: 100, y: 65535 },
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
        SCREEN_PORT_HERE.set(host.port()).unwrap();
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
            in_flight: 1,
            codec: None,
            match_resolution: false,
            sound: true,
            overlay: false,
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
    }

    #[test]
    fn a_watcher_on_an_older_version_is_sent_no_sound() {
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
        };
        write_message(&mut ch.writer, &watch).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::ScreenStart));
        let started = Instant::now();
        let mut pictures = 0;
        while started.elapsed() < Duration::from_millis(600) {
            screens.play_sound(&tone());
            match read_update(&mut ch.reader).unwrap() {
                ScreenUpdate::Sound { .. } | ScreenUpdate::Audio(_) => panic!("sound sent to an older watcher"),
                ScreenUpdate::Video { .. } => pictures += 1,
                _ => {}
            }
        }
        assert!(pictures > 0);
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
        };
        write_message(&mut ch.writer, &watch).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::ScreenError(_)));
    }
}
