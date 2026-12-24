//! The side that watches: asks another computer for its screen, shows it
//! in a window and sends the input back.

use super::*;

/// A high-polling mouse can outrun the network. Combine only adjacent
/// hovers or relative moves still waiting for the writer. An idle writer
/// wakes on the very first move.
#[derive(Clone)]
pub(super) struct Outbox {
    pub(super) ready: mpsc::Sender<()>,
    pub(super) pending: Arc<Mutex<Commands>>,
}

#[derive(Default)]
pub(super) struct Commands {
    pub(super) queue: VecDeque<(Message, Instant)>,
    // At the producer, even after the writer has taken the button press.
    pub(super) buttons: otherdesk_platform::Held,
    pub(super) input_wait: Option<Duration>,
}

impl Commands {
    pub(super) fn push(
        &mut self,
        message: Message,
        now: Instant,
        ready: &mpsc::Sender<()>,
    ) -> Result<(), mpsc::SendError<()>> {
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

    pub(super) fn pop(&mut self, now: Instant) -> Message {
        let (message, queued) = self.queue.pop_front().expect("one wake per message");
        if matches!(message, Message::Input(_)) {
            self.input_wait = self.input_wait.max(Some(now.saturating_duration_since(queued)));
        }
        message
    }
}

impl Outbox {
    pub(super) fn channel() -> (Self, impl Iterator<Item = Message>) {
        let (ready, wake) = mpsc::channel();
        let out = Self { ready, pending: Arc::default() };
        let pending = out.pending.clone();
        let messages =
            wake.into_iter().map(move |()| pending.lock().unwrap_or_else(|e| e.into_inner()).pop(Instant::now()));
        (out, messages)
    }

    pub(super) fn send(&self, message: Message) -> Result<(), mpsc::SendError<()>> {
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
    pub(super) fn take_input_wait(&self) -> Option<Duration> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).input_wait.take()
    }
}

/// The credit was already returned at decode. Only the viewer knows when
/// losing a presentation also lost the last usable picture.
pub(super) fn present(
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
pub(super) fn watch(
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
pub(super) struct Turn {
    pub(super) window: Arc<Mutex<Turns>>,
    pub(super) mine: u64,
}

#[derive(Default)]
pub(super) struct Turns {
    /// The latest stream started for the window.
    pub(super) latest: u64,
    /// A stream gave the window somewhere to send input.
    pub(super) filled: bool,
}

impl Turn {
    pub(super) fn next(window: &Arc<Mutex<Turns>>) -> Self {
        let mut turns = window.lock().unwrap_or_else(|e| e.into_inner());
        turns.latest += 1;
        Turn { window: window.clone(), mine: turns.latest }
    }

    /// The window, while it is still this stream's: no other can take it
    /// until this is dropped.
    pub(super) fn now(&self) -> Option<std::sync::MutexGuard<'_, Turns>> {
        Some(self.window.lock().unwrap_or_else(|e| e.into_inner())).filter(|t| t.latest == self.mine)
    }
}

/// What a stream sets up in its window, and clears as it ends.
pub(super) struct Window<'a> {
    pub(super) viewer: &'a dyn Viewer,
    pub(super) hearing: &'a Hearing,
    pub(super) turn: &'a Turn,
}

impl Window<'_> {
    pub(super) fn take(&self) -> Option<std::sync::MutexGuard<'_, Turns>> {
        let mut turns = self.turn.now()?;
        turns.filled = true;
        Some(turns)
    }

    pub(super) fn clear(&self) {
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
pub(super) fn signal(reading: &Streaming, latency: Option<Latency>) -> Signal {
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
pub(super) struct Hearing {
    pub(super) wanted: AtomicBool,
    pub(super) visible: AtomicBool,
    /// The other computer offers sound, so it may be asked for it (one on
    /// an older version knows nothing of it, and must not be).
    pub(super) understood: AtomicBool,
    pub(super) enhanced: AtomicBool,
    /// What it was last asked for, and the way to ask it while streaming.
    pub(super) asked: Mutex<(bool, Option<Outbox>)>,
}

impl Hearing {
    pub(super) fn new(wanted: bool) -> Self {
        Hearing { wanted: AtomicBool::new(wanted), visible: AtomicBool::new(true), ..Default::default() }
    }

    pub(super) fn on(&self) -> bool {
        self.wanted.load(Ordering::SeqCst) && self.visible.load(Ordering::SeqCst)
    }

    pub(super) fn asking(&self) -> std::sync::MutexGuard<'_, (bool, Option<Outbox>)> {
        self.asked.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Asks the other computer for its sound, or to stop it, if that
    /// changed since it was last asked.
    pub(super) fn ask(&self) {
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
pub(super) fn open_stream(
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
            virtual_display: wanted.virtual_display,
            own_monitors: wanted.own_monitors,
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
