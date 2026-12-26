//! Screen sharing. A virtual desktop tied to a paired computer holds a
//! full-screen window showing that computer's screen; while the desktop is
//! showing (and a little after, so switching back is instant) the window
//! streams video from it over a connection of its own.

mod adaptive;
mod audio;
mod desktops;
mod host;
#[cfg(all(test, windows))]
mod loopback;
#[cfg(all(test, windows))]
mod motion_start;
mod policy;
mod sender;
#[cfg(all(test, windows))]
mod simulation;
mod thumbnails;
mod timing;
mod told;
mod trace;
mod watcher;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use otherdesk_platform::scroll;
use otherdesk_platform::{
    Capture, Decoder, DesktopId, Desktops, Encoder, Frame, HeldDisplay, InputEvent, InputInjector, Monitor,
    PlatformError, PointerShape, PointerTrail, Rate, SOUND_FRAME, ScreenArea, Screens, Signal, SoundCapture,
    SoundDecoder, SoundEncoder, SoundPlayer, VideoCodec, VideoFormat, VideoFrame, VideoOptions, Viewer, video_size,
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

use adaptive::Flow;
pub(crate) use desktops::desktops_loop;
use desktops::*;
pub(crate) use host::serve;
use host::*;
use sender::*;
use thumbnails::*;
pub(crate) use told::Told;
pub(crate) use watcher::screen_port;
use watcher::*;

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

/// How long the host waits for a computer's stream before to let go of the
/// screen, before it refuses the new one. Less than the watcher waits.
const CAPTURE_WAIT: Duration = Duration::from_secs(3);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::Status;
    use crate::node::tests::status_of;
    use crate::node::tests::{not_redialed, pair, wait_for};
    use crate::node::{Node, NodeConfig};
    use crate::settings::Settings;
    use otherdesk_platform::{
        Frame, InputEvent, MemoryDesktops, MemoryScreens, MemoryViewer, MouseButton, OwnMonitors, Shortcut,
    };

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
            not_redialed(&a, host.id);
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
        not_redialed(&a, id);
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

    /// A still screen that, each time it waits for a picture, says so and
    /// waits for the watcher to move the pointer; then says whether it
    /// knows of that move.
    struct MovedMeanwhile {
        trail: PointerTrail,
        waiting: mpsc::Sender<Option<bool>>,
        moved: mpsc::Receiver<(u16, u16)>,
    }

    impl Capture for MovedMeanwhile {
        fn next(&mut self, _: Duration) -> otherdesk_platform::Result<bool> {
            let _ = self.waiting.send(None);
            if let Ok(to) = self.moved.recv() {
                let _ = self.waiting.send(Some(self.trail.lock().unwrap().contains(&to)));
            }
            Ok(false)
        }
        fn frame(&self) -> Option<&Frame> {
            None
        }
        fn pointer_put_at(&mut self, trail: &PointerTrail) {
            self.trail = trail.clone();
        }
    }

    struct MovedScreens(MemoryScreens, Mutex<Option<MovedMeanwhile>>);

    impl Screens for MovedScreens {
        fn capture(&self, _: Option<usize>) -> otherdesk_platform::Result<Box<dyn Capture>> {
            Ok(Box::new(self.1.lock().unwrap().take().expect("one capture")))
        }
        fn encoder(&self, w: u32, h: u32, options: &VideoOptions) -> otherdesk_platform::Result<Box<dyn Encoder>> {
            self.0.encoder(w, h, options)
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

    /// Otherwise the pointer it moved is taken for someone else's, and
    /// shows a second time, in the picture.
    #[test]
    fn a_move_that_comes_while_waiting_for_a_picture_is_the_watchers() {
        use otherdesk_proto::FrameRate;
        for fps in [FrameRate::Auto, FrameRate::Fps120] {
            let (waiting, told) = mpsc::channel();
            let (moves, moved) = mpsc::channel();
            let capture = MovedMeanwhile { trail: PointerTrail::default(), waiting, moved };
            let screens = Arc::new(MovedScreens(MemoryScreens::new(), Mutex::new(Some(capture))));
            let (from, _updates) = streamed(screens, request(StreamQuality::Max, fps), FrameFeedback::default());
            for x in 0..20 {
                assert_eq!(told.recv_timeout(Duration::from_secs(5)), Ok(None));
                from.pointer.lock().unwrap().push_back((x, 7));
                moves.send((x, 7)).unwrap();
                assert_eq!(told.recv_timeout(Duration::from_secs(5)), Ok(Some(true)), "{fps:?}, move {x}");
            }
            from.end();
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
        let (ch, answer) = ask_screen(host, me, screen);
        assert!(matches!(answer, Message::ScreenReady(_)), "{answer:?}");
        ch
    }

    fn ask_screen(host: &Node, me: &Node, screen: (u16, u16)) -> (Channel, Message) {
        ask_screen_tuned(host, me, screen, StreamTuning::default())
    }

    fn ask_screen_tuned(host: &Node, me: &Node, screen: (u16, u16), tuning: StreamTuning) -> (Channel, Message) {
        let tcp = TcpStream::connect(crate::node::tests::addr(host)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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
            tuning: Some(tuning),
        };
        write_message(&mut ch.writer, &watch).unwrap();
        let answer = read_message(&mut ch.reader).unwrap();
        (ch, answer)
    }

    #[test]
    fn a_virtual_display_is_on_only_for_streams_that_ask_and_its_lack_is_told() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        screens.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));
        let host = node_with_screens(ha.path(), "host", &screens, &MemoryDesktops::new(&["Main"]));
        let watcher = crate::node::tests::node(hb.path(), "watcher");
        pair(&host, &watcher);
        let own_monitors = OwnMonitors::Unchanged;
        let tuning = StreamTuning { virtual_display: true, own_monitors, refresh_hz: Some(120), ..Default::default() };
        let told = |ch: &mut Channel| loop {
            if let ScreenUpdate::Report(report) = read_update(&mut ch.reader).unwrap() {
                break report.fallback;
            }
        };

        // Without the driver the screen shows anyway, in its best mode.
        let (mut ch, answer) = ask_screen_tuned(&host, &watcher, (2880, 1800), tuning);
        assert!(matches!(answer, Message::ScreenReady(_)), "{answer:?}");
        assert_eq!(told(&mut ch), Some(Fallback::NoVirtualDisplay));
        assert_eq!((screens.matched(), screens.virtual_displays().0), (vec![(2880, 1800)], vec![]));
        // One kept for somebody else is in the way of it.
        assert_eq!(screens.own_monitors_asked(), 1);
        ch.writer.shutdown();
        wait_for("the first stream to end", || host.snapshot().watched_by.is_empty());

        screens.install_virtual_display();
        let (mut ch, answer) = ask_screen_tuned(&host, &watcher, (2880, 1800), tuning);
        assert!(matches!(answer, Message::ScreenReady(_)), "{answer:?}");
        assert_ne!(told(&mut ch), Some(Fallback::NoVirtualDisplay));
        assert_eq!(screens.virtual_displays(), (vec![(2880, 1800, 120, own_monitors)], 1));
        // It is what shows, though it isn't the main monitor.
        assert_eq!(screens.captured(), [None, Some(1)]);
        // Nothing to match: it is that size.
        assert_eq!(screens.matched().len(), 1);
        assert_eq!(screens.own_monitors_asked(), 1);
        // Left for a while, it waits for the watcher to come back.
        assert!(screens.virtual_display_watched());
        write_message(&mut ch.writer, &Message::Visible(false)).unwrap();
        wait_for("it to be left", || !screens.virtual_display_watched());
        write_message(&mut ch.writer, &Message::Visible(true)).unwrap();
        wait_for("it to be watched again", || screens.virtual_display_watched());
        assert_eq!(screens.virtual_displays().1, 1);
        // Someone there needs their monitors: the stream ends with it.
        write_message(&mut ch.writer, &Message::Visible(false)).unwrap();
        screens.use_here();
        wait_for("it to be let go of", || screens.virtual_displays().1 == 0);
        wait_for("its stream to end", || host.snapshot().watched_by.is_empty());

        let _ch = dial_screen(&host, &watcher, (2880, 1800));
        assert_eq!(screens.virtual_displays().0.len(), 1);
        assert_eq!(screens.own_monitors_asked(), 2);
        assert_eq!(screens.captured().last(), Some(&None));
    }

    #[test]
    fn a_new_stream_waits_for_the_one_before_to_let_go_of_the_screen() {
        let homes = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let screens = MemoryScreens::new();
        screens.capture_once();
        screens.set_screen(Frame::filled(8, 8, [1, 2, 3, 255]));
        let host = node_with_screens(homes[0].path(), "host", &screens, &MemoryDesktops::new(&["Main"]));
        let watcher = crate::node::tests::node(homes[1].path(), "watcher");
        let other = crate::node::tests::node(homes[2].path(), "other");
        pair(&host, &watcher);
        pair(&host, &other);
        let before = dial_screen(&host, &watcher, (1920, 1080));
        std::thread::scope(|scope| {
            let after = scope.spawn(|| dial_screen(&host, &watcher, (1920, 1080)));
            std::thread::sleep(Duration::from_millis(300));
            assert!(!after.is_finished(), "answered while the screen was taken");
            before.writer.shutdown();
            let _after = after.join().unwrap();

            // That one stays: refused in the end, and at once a computer
            // that no stream is about to make room for.
            let asked = Instant::now();
            let (_, answer) = ask_screen(&host, &other, (1920, 1080));
            assert!(matches!(answer, Message::ScreenError(_)), "{answer:?}");
            assert!(asked.elapsed() < CAPTURE_WAIT, "{:?}", asked.elapsed());
            let asked = Instant::now();
            let (_, answer) = ask_screen(&host, &watcher, (1920, 1080));
            assert!(matches!(answer, Message::ScreenError(_)), "{answer:?}");
            assert!(asked.elapsed() >= CAPTURE_WAIT, "{:?}", asked.elapsed());
        });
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
        not_redialed(&a, host.id);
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
