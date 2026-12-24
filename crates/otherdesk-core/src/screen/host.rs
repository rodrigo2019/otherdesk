//! The side whose screen is watched: lets a paired computer in, takes its
//! input and answers, sends the sound, and ends the stream.

use super::*;

/// What the thread reading the watcher's messages tells the one sending
/// pictures.
#[derive(Default)]
pub(super) struct FromWatcher {
    pub(super) keyframe: AtomicBool,
    pub(super) done: AtomicBool,
    pub(super) flow: Mutex<Flow>,
    pub(super) wake: timing::Wake,
    pub(super) feedback: Mutex<policy::Credits>,
    pub(super) injection: Mutex<Samples>,
    pub(super) no_scroll: AtomicBool,
    pub(super) input_at: Mutex<Option<Instant>>,
    /// Where the watcher put the pointer lately, latest last.
    pub(super) pointer: Mutex<VecDeque<(u16, u16)>>,
    /// When the watcher last moved the pointer.
    pub(super) moved_at: Mutex<Option<Instant>>,
    /// When Windows last refused the watcher's input (a program running
    /// as administrator in front, say).
    pub(super) refused_at: Mutex<Option<Instant>>,
    /// The monitor the watcher asked to see, until the stream takes it,
    /// and whether it is still switching to it: input waits meanwhile, so
    /// what the watcher sends after asking (a drag carried over) lands
    /// on the monitor it asked for.
    pub(super) monitor: Mutex<(Option<usize>, bool)>,
    pub(super) switched: Condvar,
    /// Where the monitor showing is, for the pointer to land on it.
    pub(super) area: Mutex<Option<ScreenArea>>,
    /// The size of thumbnails the watcher asks for, while it does.
    pub(super) thumbnails: Mutex<Option<(u32, u32)>>,
    /// Thumbnails taken (monitor, PNG), waiting to be sent.
    pub(super) thumbnails_ready: Mutex<Vec<(u8, Vec<u8>)>>,
    /// The watcher wants this computer's sound.
    pub(super) sound: AtomicBool,
    /// Replays the watcher's input, until it may send no more. What it
    /// still held down is let go of as this goes.
    pub(super) injector: Mutex<Option<Box<dyn InputInjector>>>,
    /// The streams that were here before this one are gone, and with them
    /// the display mode they may have held.
    pub(super) rematch: AtomicBool,
    /// Why the watcher doesn't get the virtual display it asked for.
    pub(super) no_virtual_display: Option<Fallback>,
    /// The virtual display it gets, until the stream ends.
    pub(super) display: Mutex<Option<Box<dyn HeldDisplay>>>,
}

impl FromWatcher {
    fn display(&self) -> std::sync::MutexGuard<'_, Option<Box<dyn HeldDisplay>>> {
        self.display.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn credits(&self) -> std::sync::MutexGuard<'_, policy::Credits> {
        self.feedback.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn sent(&self, start: Instant, bytes: usize, frame: Submission, engine: Option<Engine>) {
        self.credits().sent(frame, engine);
        self.flow().sent(start, bytes, frame.motion, frame.cost);
    }

    pub(super) fn new_generation(&self, policy: &mut policy::Policy) {
        policy.reset_samples();
        self.credits().restart();
        let mut flow = self.flow();
        flow.set_fps(policy.effective());
        flow.new_encoder();
    }

    pub(super) fn flow(&self) -> std::sync::MutexGuard<'_, Flow> {
        self.flow.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn injector(&self) -> std::sync::MutexGuard<'_, Option<Box<dyn InputInjector>>> {
        self.injector.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// No more pictures, sound or input: each thread of the stream ends at
    /// its next step.
    pub(super) fn end(&self) {
        self.done.store(true, Ordering::SeqCst);
        self.wake.notify_one();
        self.switched.notify_all();
    }

    /// Waits, a while at most, until the monitor the watcher asked for
    /// shows (or can't).
    pub(super) fn wait_for_monitor(&self) {
        let asked = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .switched
            .wait_timeout_while(asked, MONITOR_WAIT, |(_, switching)| *switching && !self.done.load(Ordering::SeqCst));
    }

    /// The monitor asked for shows now, unless another was asked for
    /// since.
    pub(super) fn monitor_switched(&self) {
        let mut asked = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        if asked.0.is_none() {
            asked.1 = false;
            self.switched.notify_all();
        }
    }
}

/// The connection to the watcher, which the pictures and the sound share,
/// each update whole.
pub(super) struct ToWatcher(pub(super) Mutex<SecureWriter>);

impl ToWatcher {
    pub(super) fn put(&self, update: &ScreenUpdate) -> std::result::Result<(), otherdesk_proto::ProtoError> {
        write_update(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()), update)
    }
}

/// Captures the screen for a new stream to the computer called `name`.
/// Windows lets a program capture a monitor only once at a time, and the
/// stream that computer had before, told to end just now, can take a
/// moment to let go of it. So can Windows to have a monitor ready that just
/// came on (`settling`). `monitor` is the one to capture, the main one
/// if `None`, or if it isn't there in the end.
fn capture_after(
    inner: &Inner,
    screens: &dyn Screens,
    name: &str,
    monitor: Option<usize>,
    settling: bool,
) -> otherdesk_platform::Result<Box<dyn Capture>> {
    let older = || inner.state().watchers.iter().filter(|(_, n)| n == name).map(|(s, _)| *s).collect::<Vec<_>>();
    let started = Instant::now();
    loop {
        let before = older();
        let e = match screens.capture(monitor) {
            // Another one, while it comes on.
            Ok(capture)
                if settling && monitor.is_some_and(|m| m != capture.showing()) && started.elapsed() < CAPTURE_WAIT =>
            {
                drop(capture);
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Ok(capture) => return Ok(capture),
            Err(e) => e,
        };
        // Tried again once one of them ended.
        while older() == before {
            if (before.is_empty() && !settling) || started.elapsed() >= CAPTURE_WAIT {
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(if settling { 100 } else { 10 }));
            if settling {
                break;
            }
        }
    }
}

/// Turns on the virtual display the watcher asked for, if it did: held by
/// what this returns, or why there is none.
fn virtual_display(
    screens: &dyn Screens,
    request: &Request,
) -> std::result::Result<Option<Box<dyn HeldDisplay>>, Fallback> {
    let Some(tuning) = request.tuning.filter(|t| t.virtual_display) else { return Ok(None) };
    let hz = tuning.refresh_hz.unwrap_or(60);
    screens.virtual_display(request.most, hz, tuning.own_monitors).map(Some).map_err(|e| {
        eprintln!("otherdesk: no virtual display: {e}");
        match e {
            PlatformError::NotInstalled(_) | PlatformError::Unsupported => Fallback::NoVirtualDisplay,
            PlatformError::Os(_) => Fallback::VirtualDisplay,
        }
    })
}

/// Sends our screen to a paired computer, on the connection it opened for
/// it, until it closes it.
pub(crate) fn serve(inner: &Arc<Inner>, remote: DeviceId, mut ch: Channel, mut request: Request) {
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
    // Before the capture, which is then of that one.
    let (display, no_virtual_display) = match virtual_display(&*screens, &request) {
        Ok(display) => (display, None),
        Err(why) => (None, Some(why)),
    };
    // It has the watcher's size already.
    request.match_screen &= display.is_none();
    let settling = match (&display, no_virtual_display) {
        (Some(_), _) | (None, Some(Fallback::VirtualDisplay)) => true,
        _ => screens.own_monitors(),
    };
    let monitor = display.as_ref().and_then(|d| d.monitor());
    let capture = match capture_after(inner, &*screens, &name, monitor, settling) {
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
        no_virtual_display,
        display: Mutex::new(display),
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
                        if let Some(display) = &*from.display() {
                            display.watched(visible);
                        }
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
    // The thread reading from the watcher may last a little longer.
    drop(from.display().take());
}

/// Ends a live stream once `remote` may no longer see this screen: it was
/// unpaired, or the screen is no longer shared. Also when its virtual
/// display went while it wasn't looking: it asks again as it comes back.
/// Tells it, too, when the streams that were here before it are gone.
pub(super) fn guard(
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
        if from.display().as_ref().is_some_and(|d| d.gone()) {
            break;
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

/// Sends this computer's sound while the watcher wants it and this
/// computer shares it, telling the watcher whether it does, until the
/// stream ends. Captured only while sent.
pub(super) fn send_sound(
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
