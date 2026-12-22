//! The desktops tied to computers: a window on each, streaming while it
//! shows.

use super::*;

/// A desktop tied to a computer: its window, and the stream into it.
pub(super) struct View {
    pub(super) computer: DeviceId,
    pub(super) viewer: Arc<dyn Viewer>,
    pub(super) stream: Option<Stream>,
    pub(super) turns: Arc<Mutex<Turns>>,
    /// The stream before, told to end then: the next one waits for it, so
    /// the window and the other computer's display mode are free.
    pub(super) ending: Option<(Arc<OnceLock<Option<u16>>>, Instant)>,
    /// When the desktop stopped showing.
    pub(super) left_at: Option<Instant>,
    pub(super) retry_at: Option<Instant>,
    pub(super) incompatible: Option<u16>,
    pub(super) told: String,
    /// Whether the window was last told to keep the connection's numbers
    /// on the screen: told again only when the setting changes, so a
    /// choice made in the window isn't undone before it is saved.
    pub(super) pinned: Option<bool>,
    /// Since when, and when last, it was sent Wake-on-LAN packets while
    /// not connected.
    pub(super) waking: Option<(Instant, Instant)>,
}

#[derive(Clone)]
pub(super) struct Stream {
    /// What it asked the other computer for.
    pub(super) settings: StreamSettings,
    /// How the computer was connected when it started, if it was.
    pub(super) route: Option<Route>,
    pub(super) closer: Arc<Mutex<Option<TcpStream>>>,
    pub(super) stopping: Arc<AtomicBool>,
    /// Set on completion, with the incompatible protocol if one answered.
    pub(super) finished: Arc<OnceLock<Option<u16>>>,
    pub(super) hearing: Arc<Hearing>,
    pub(super) turn: Arc<Turn>,
}

impl Stream {
    pub(super) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(tcp) = self.closer.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tcp.shutdown(Shutdown::Both);
        }
    }
}

impl View {
    pub(super) fn end_stream(&mut self) {
        if let Some(s) = self.stream.take() {
            s.stop();
            self.ending = Some((s.finished, Instant::now()));
        }
    }

    /// Whether the stream before still has to end, for so long at most.
    pub(super) fn ending(&mut self) -> bool {
        self.ending = self.ending.take().filter(|(done, told)| done.get().is_none() && told.elapsed() < END_WAIT);
        self.ending.is_some()
    }

    pub(super) fn status(&mut self, text: String) {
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
    let mut no_window: HashMap<DesktopId, Told> = HashMap::new();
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
        no_window.retain(|desktop, _| ties.contains_key(desktop));
        for (desktop, computer) in &ties {
            if views.contains_key(desktop) || !list.iter().any(|d| d.id == *desktop) {
                continue;
            }
            let name = computer_name(&node, *computer);
            let opened = screens.viewer(&format!("{name} – Otherdesk"), Some(desktop));
            let told = no_window.entry(desktop.clone()).or_default();
            told.say(&format!("open a window for {name}'s screen"), opened.as_ref().err());
            // Tried again the next time around.
            let Ok(viewer) = opened else { continue };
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

pub(super) fn computer_name(inner: &Inner, id: DeviceId) -> String {
    let st = inner.state();
    st.sessions
        .get(&id)
        .map(|s| s.name.clone())
        .or_else(|| st.paired.get(&id).map(|p| p.name.clone()))
        .unwrap_or_else(|| id.short())
}

/// Starts streaming `view`'s computer into it; a failure says why in the
/// window unless `quietly`.
pub(super) fn start_stream(inner: &Arc<Inner>, view: &mut View, name: &str, quietly: bool) -> Stream {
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
