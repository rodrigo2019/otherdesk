//! Otherdesk's desktop app: an icon in the system tray and a window to find,
//! pair and manage the computers it works with.
//!
//! Closing the window keeps Otherdesk running in the tray; "Quit" in the tray
//! menu ends it. Opening it again shows the window of the one running.
//!
//! ```sh
//! cargo run -p otherdesk-app                                                   # tray + window
//! cargo run -p otherdesk-app -- --tray                                         # tray only (starting with Windows)
//! cargo run -p otherdesk-app -- --list-scenes                                  # sample states
//! cargo run -p otherdesk-app -- --snap target/ui.png --scene pairing --scale 2 # render headless
//! ```

// Allowed in one function of `log`.
#![deny(unsafe_code)]
// No console window next to the app in release builds; debug builds keep it
// for logs and the headless tooling.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod diagnostics;
mod engine;
mod find;
mod home_lock;
mod icons;
mod launch;
mod log;
mod pages;
mod pairing;
mod paused;
mod shell;
mod theme;
mod tray;
#[cfg(test)]
mod ui_tests;
mod whats_new;
mod widgets;

use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use otherdesk_core::{
    Acceleration, Adaptive, Chroma, ClipboardActivity, Computer, Copied, DesktopId, DesktopView, DeviceId, DriveState,
    Engine as VideoEngine, Error, FrameRate, InternetStatus, Latency, Link, Me, N0_SERVERS, Node, PairingCode,
    PeerVersion, Problem, RemoteUpdate, Settings, Snapshot, Status, StreamProfile, StreamQuality, Streaming,
    UpdateReply, VideoCodec, VideoFormat, Wake,
};
use otherdesk_update::{Download, Release, State as UpdateState, Updates};
use rune::{App, AppHandle, AppSpec, Key, KeyEvent, Pixels, TextEdit, Titlebar, Tx, WindowBackdrop, WindowOptions};

use engine::Engine;
use find::{Find, Trying};
use launch::Launch;
use paused::Shared;
use shell::{Page, TITLEBAR_HEIGHT};

struct Ui {
    /// Otherdesk behind the window; `None` in sample scenes and until the
    /// window is ready.
    engine: Option<Engine>,
    net: Option<Snapshot>,
    /// Why Otherdesk couldn't start.
    failed: Option<String>,
    error: Option<String>,
    /// The logo in the window's own titlebar, decoded once.
    logo: Pixels,
    /// The page the sidebar has open.
    page: Page,
    /// Show individual video settings below the profile.
    advanced: bool,
    /// The computer whose live stream details are open.
    diagnostics: Option<DeviceId>,
    /// "Your own relay" is chosen under This computer: its address shows,
    /// to type or change.
    own_relay: bool,
    /// The relay's address as typed there. It is used (and kept in the
    /// settings) when the person says so.
    relay: TextEdit,
    /// Windows draws Mica only behind the window in front; behind the others
    /// the window paints its own background.
    focused: bool,
    /// The Otherdesk service, where there can be one; `None` until looked at.
    service: Option<Service>,
    /// Checking GitHub for a newer Otherdesk; `None` in sample scenes.
    updates: Option<Updates>,
    /// What the checks last found.
    update: UpdateState,
    /// What's New is open in the sheet: once after an update, or from This
    /// computer.
    whats_new: bool,
    /// This version's release notes, read once from the built-in file.
    notes: Option<whats_new::Release>,
    /// "Copy diagnostics" was just pressed.
    copied: bool,
    /// Who is asking to pair.
    pairing: pairing::Queue,
    /// What was pressed and asks to be sure first.
    confirm: Option<Confirm>,
    /// What was shared before sharing was paused, as last heard. Shown
    /// through [`Ui::paused`].
    paused: Option<Shared>,
    /// What the tray shows.
    tray: tray::State,
    /// Finding computers that don't show by themselves.
    find: Find,
    /// A sample scene (`--scene`, `--snap`): nothing it does is saved.
    sample: bool,
}

/// What one press shouldn't do: its row asks first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Confirm {
    Unpair(DeviceId),
    Update(DeviceId),
}

/// The Windows service that shows this computer's lock and sign-in screens
/// and UAC prompts to paired computers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Service {
    Missing,
    Stopped,
    Running,
    /// Windows is asking whether to allow installing or removing it.
    Busy,
}

impl Service {
    fn now() -> Option<Service> {
        cfg!(windows).then(|| match (otherdesk_core::service::installed(), otherdesk_core::service::running()) {
            (_, true) => Service::Running,
            (true, false) => Service::Stopped,
            (false, _) => Service::Missing,
        })
    }
}

impl Ui {
    fn new() -> Self {
        Ui {
            engine: None,
            net: None,
            failed: None,
            error: None,
            logo: logo(),
            page: Page::Overview,
            advanced: false,
            diagnostics: None,
            own_relay: false,
            relay: TextEdit::new(""),
            focused: true,
            service: None,
            updates: None,
            update: UpdateState::default(),
            whats_new: false,
            notes: whats_new::notes_for(whats_new::VERSION),
            copied: false,
            pairing: pairing::Queue::default(),
            confirm: None,
            paused: None,
            tray: tray::State::default(),
            find: Find::default(),
            sample: Launch::read(std::env::args_os().skip(1)).sample,
        }
    }

    /// Opens `page`, leaving behind what the last one said and asked.
    fn go(&mut self, page: Page) {
        self.page = page;
        self.error = None;
        self.confirm = None;
        self.copied = false;
        self.own_relay = false;
        if self.whats_new {
            whats_new::close(self);
        }
    }

    fn is_pairing(&self) -> bool {
        self.net.as_ref().is_some_and(|net| self.pairing.asking(net).is_some())
    }

    /// Shows Otherdesk as it is now. Says whether to open the window.
    fn follow(&mut self, net: Snapshot) -> bool {
        self.find.see(self.net.as_ref(), &net);
        let open = self.pairing.see(&net, Instant::now());
        // Nothing left to be sure about.
        if let Some(Confirm::Unpair(id) | Confirm::Update(id)) = self.confirm
            && !net.computers.iter().any(|c| c.id == id && c.status.is_paired())
        {
            self.confirm = None;
        }
        self.net = Some(net);
        self.update_tray();
        open
    }

    /// Has the tray say what is so now.
    fn update_tray(&mut self) {
        let net = self.net.as_ref();
        let now = tray::State {
            running: net.is_some() && self.failed.is_none(),
            failed: self.failed.is_some(),
            paused: self.paused().is_some(),
            watched_by: net.map(|n| n.watched_by.clone()).unwrap_or_default(),
            browsed_by: net.map(|n| n.browsed_by.clone()).unwrap_or_default(),
        };
        if !self.sample && self.tray != now {
            tray::update(&now);
            self.tray = now;
        }
    }

    /// What a pause turned off, while it is off: the settings say what is
    /// shared, whatever became of the pause.
    fn paused(&self) -> Option<&Shared> {
        let shares = self.net.as_ref().is_some_and(|net| paused::shares(&net.settings));
        self.paused.as_ref().filter(|_| !shares)
    }

    /// Shares again what was shared before the pause.
    fn resume(&mut self) {
        self.error = None;
        if let Some(engine) = &self.engine {
            engine.pause(false);
        }
    }

    /// "Codes match": confirms the code that was on the screen, and no
    /// other one that took its place since.
    fn confirm_pairing(&mut self, id: DeviceId, shown: PairingCode) {
        self.with_node_apart(move |n| {
            let same = |c: &Computer| c.id == id && matches!(c.status, Status::Pairing { code, .. } if code == shown);
            if n.snapshot().computers.iter().any(same) {
                n.confirm(id);
            }
            Ok(())
        });
    }

    fn decline_pairing(&mut self, id: DeviceId) {
        self.pairing.decline(id, Instant::now());
        self.with_node_apart(move |n| {
            n.reject(id);
            Ok(())
        });
    }

    /// "Restart to update": starts the downloaded setup and quits, so it can
    /// replace this app. Windows asks first; setup starts Otherdesk again.
    fn restart_to_update(&mut self) {
        let (Some(updates), Some(engine)) = (self.updates.clone(), &self.engine) else { return };
        let handle = engine.handle();
        self.error = None;
        std::thread::spawn(move || match updates.start_setup() {
            Ok(()) => handle.quit(),
            Err(e) => {
                let message = format!("Couldn't update Otherdesk: {e}.");
                handle.update(move |s: &mut Ui, _| s.error = Some(message));
            }
        });
    }

    /// Installs (or updates) the service, or removes it, with `otherdesk.exe`
    /// next to this app, as administrator: Windows asks first.
    fn set_service(&mut self, install: bool) {
        let Some(handle) = self.engine.as_ref().map(Engine::handle) else { return };
        self.service = Some(Service::Busy);
        self.error = None;
        std::thread::spawn(move || {
            let result = change_service(install);
            let service = Service::now();
            handle.update(move |s: &mut Ui, _| {
                s.service = service;
                if let Err(e) = result {
                    s.error = Some(e);
                }
            });
        });
    }

    /// Tries to start Otherdesk again.
    fn retry(&mut self) {
        if let Some(engine) = &self.engine {
            self.failed = None;
            engine.start();
        }
    }

    /// Asks paired computer `id` to update itself: its row says how that
    /// goes, so what comes of it isn't an error of the window's.
    fn update_remote(&mut self, id: DeviceId) {
        self.with_node_apart(move |n| {
            // Its row says why it couldn't be asked.
            let _ = n.update_remote(id);
            Ok(())
        });
    }

    /// Changes something in Otherdesk, off the window's thread and after
    /// the changes asked before. The window follows once it's done. What
    /// went wrong before is over.
    fn with_node(&mut self, f: impl FnOnce(&Node) -> Result<(), Error> + Send + 'static) {
        self.error = None;
        if let Some(engine) = &self.engine {
            engine.ask(f);
        }
    }

    /// The same for what can take long, or mustn't wait for what does.
    fn with_node_apart(&mut self, f: impl FnOnce(&Node) -> Result<(), Error> + Send + 'static) {
        self.error = None;
        if let Some(engine) = &self.engine {
            engine.ask_apart(f);
        }
    }

    /// Reaches paired computers over the internet through `server` (a
    /// relay's address, or [`N0_SERVERS`]), or only on the local network
    /// with `None`.
    fn set_internet(&mut self, server: Option<String>) {
        self.with_node(|n| n.set_settings(Settings { internet: server, ..n.settings() }));
    }

    /// "Use this relay": through the address typed. Choosing "Your own
    /// relay" alone changes nothing yet.
    fn use_own_relay(&mut self) {
        let typed = self.relay.text.trim().to_owned();
        if !typed.is_empty() {
            self.set_internet(Some(typed));
        }
    }
}

/// `words` as a sentence: with a capital and a full stop.
fn sentence(words: &str) -> String {
    let mut chars = words.trim().trim_end_matches('.').chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
    format!("{first}{}.", chars.as_str())
}

/// The relay's address as people type it: `https://` and the last `/` are
/// understood.
fn relay_as_typed(url: &str) -> &str {
    url.trim().trim_start_matches("https://").trim_end_matches('/')
}

fn change_service(install: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|me| Some(me.parent()?.join(if cfg!(windows) { "otherdesk.exe" } else { "otherdesk" })))
        .filter(|exe| exe.is_file())
        .ok_or(
            "The service is otherdesk.exe, and it isn't next to this app: build it with `cargo build -p otherdesk`.",
        )?;
    let args = if install {
        format!("service install --home \"{}\"", otherdesk_core::default_home().display())
    } else {
        "service uninstall".to_owned()
    };
    let doing = if install { "install" } else { "remove" };
    match otherdesk_core::service::run_elevated(&exe, &args) {
        Ok(0) => Ok(()),
        Ok(_) => Err(format!(
            "Couldn't {doing} the service. `otherdesk service {}` in a terminal run as administrator says why.",
            if install { "install" } else { "uninstall" }
        )),
        Err(e) => Err(format!("Couldn't {doing} the service: {e}")),
    }
}

/// Ctrl/Cmd+W closes the window (Otherdesk stays in the tray), Ctrl/Cmd+Q
/// quits, Ctrl/Cmd+1 to 5 open the pages in the sidebar's order, Escape
/// closes What's New. The pairing dialog hears its own Escape.
fn on_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Command('w') => tx.close_window(),
        Key::Command('q') => tx.quit(),
        Key::Command(c @ '1'..='5') => {
            // Not from under a code being compared.
            if !s.is_pairing() {
                s.go(Page::ALL[c as usize - '1' as usize]);
            }
        }
        Key::Escape if s.whats_new => whats_new::close(s),
        _ => return false,
    }
    true
}

fn main() {
    let launch = Launch::read(std::env::args_os().skip(1));
    let home = otherdesk_core::default_home();
    if launch.sample {
        if !cfg!(debug_assertions) {
            eprintln!("otherdesk: only a debug build draws sample states (cargo run -p otherdesk-app)");
            std::process::exit(2);
        }
        if launch.headless {
            launch::give_up_drawing();
        }
    } else {
        // Opened again: the one running shows its window.
        if !rune::single_instance(&launch::instance_id(&home)) {
            return;
        }
        log::start(&home);
    }

    // The window and the taskbar show the icon `build.rs` puts in the .exe.
    #[cfg(windows)]
    rune::set_app_icon_resource(APP_ICON_ID);

    let app = App::new(spec())
        // Windows 11 draws Mica behind the sidebar and the titlebar; elsewhere the
        // window paints its own background.
        .window_options(WindowOptions { transparent: true, ..Default::default() })
        .window_backdrop(WindowBackdrop::Mica)
        .on_focus(|s, focused, _| s.focused = focused)
        // Our own titlebar in place of Windows': the view draws it, Rune adds the
        // caption buttons and keeps snap layouts, resizing and the window menu.
        .titlebar(Titlebar::new(TITLEBAR_HEIGHT))
        .keep_running();

    let handle = app.handle();
    let again = app.handle();
    // Started after the first frame so the window shows at once. Rune skips
    // `on_ready` in headless runs, so those touch neither the network nor the tray.
    // A sample scene opened in a real window stays a sample: no network to
    // overwrite it and no second tray icon next to a running Otherdesk.
    let app = app
        .on_open_args(move |_, opened, _| {
            // Windows starting its programs again isn't someone asking for it.
            if !Launch::read(opened.args()).tray_only {
                again.open();
            }
        })
        // Once per window: one closed and opened again is another.
        .on_ready(move |_| {
            if launch.sample || ENGINE.get().is_some() {
                return;
            }
            // Before the node starts: on a first launch it creates the identity
            // that tells a first install from an update.
            if whats_new::decide(&home) {
                handle.update(|s: &mut Ui, _| s.whats_new = true);
            }
            match tray::show(handle.clone()) {
                Ok(()) if launch.tray_only => handle.close(),
                Ok(()) => {}
                Err(err) => log::note(&format!("no tray icon: {err}")),
            }
            let updates = start_updates(handle.clone(), &home);
            let engine = ENGINE.get_or_init(|| Engine::new(handle.clone(), home.clone(), updates));
            let mine = engine.clone();
            handle.update(move |s: &mut Ui, _| s.engine = Some(mine));
            engine.start();
        });

    // Rune ends the process once the app has quit: nothing after `run` runs.
    rune::fast_exit(quit);
    app.run();
}

/// Otherdesk behind the window, for [`quit`].
static ENGINE: OnceLock<Engine> = OnceLock::new();

/// The last thing before the process ends, with the window and the tray
/// icon gone.
fn quit() {
    if let Some(engine) = ENGINE.get() {
        engine.stop(QUITTING);
    }
    // Someone who opened it while it quit gets a new one now.
    rune::release_instance();
}

/// How long quitting waits for connections to end.
const QUITTING: Duration = Duration::from_secs(3);

fn spec() -> AppSpec<Ui> {
    AppSpec {
        on_key: Some(on_key),
        scenes: &[
            ("empty", scene_empty),
            ("nothing-found", scene_nothing_found),
            ("connecting-by-address", scene_connecting_by_address),
            ("couldnt-start", scene_couldnt_start),
            ("computers", scene_computers),
            ("pairing", scene_pairing),
            ("pairing-queue", scene_pairing_queue),
            ("pairing-declined", scene_pairing_declined),
            ("pairing-failed", scene_pairing_failed),
            ("confirm-unpair", scene_confirm_unpair),
            ("confirm-update", scene_confirm_update),
            ("error", scene_error),
            ("screen", scene_screen),
            ("screen-advanced", scene_screen_advanced),
            ("screen-details", scene_screen_details),
            ("screen-service", scene_screen_service),
            ("screen-lossless", scene_screen_lossless),
            ("paused", scene_paused),
            ("paused-screen", scene_paused_screen),
            ("paused-files", scene_paused_files),
            ("clipboard", scene_clipboard),
            ("files", scene_files),
            ("this-computer", scene_this_computer),
            ("internet-off", scene_internet_off),
            ("internet-relay", scene_internet_relay),
            ("internet-relay-new", scene_internet_relay_new),
            ("internet-away", scene_internet_away),
            ("other-versions", scene_other_versions),
            ("update-ready", scene_update_ready),
            ("update-available", scene_update_available),
            ("whats-new", scene_whats_new),
        ],
        families: theme::ty::FAMILIES,
        min_size: Some((640.0, 480.0)),
        ..AppSpec::new("Otherdesk", (940.0, 660.0), Ui::new, shell::view)
    }
}

/// Asks GitHub for a newer Otherdesk now and then, in the background.
fn start_updates(handle: AppHandle<Ui>, home: &Path) -> Updates {
    // The handle is used from the checking thread; a mutex makes it shareable.
    let notify = Mutex::new(handle.clone());
    let updates = Updates::start(home, move |state| {
        notify.lock().unwrap_or_else(|e| e.into_inner()).update(move |s: &mut Ui, _| s.update = state);
    });
    let kept = updates.clone();
    handle.update(move |s: &mut Ui, _| {
        s.update = kept.state();
        s.updates = Some(kept);
    });
    updates
}

/// The logo for the titlebar: the 64 px drawing, sharp up to 3× scaling.
fn logo() -> Pixels {
    const PNG: &[u8] = include_bytes!("../../../assets/brand/png/otherdesk-64.png");
    // The file is built in, so this only fails if it's replaced by a broken one.
    decode_png(PNG).map(|(w, h, rgba)| Pixels::from_rgba(w, h, rgba)).unwrap_or_default()
}

/// A PNG's width, height and RGBA pixels.
fn decode_png(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect(),
        _ => return None,
    };
    Some((info.width, info.height, rgba))
}

/// The id `build.rs` gives the .exe's icon resource.
#[cfg(windows)]
const APP_ICON_ID: u16 = 1;

// Sample states for `--scene`, so the window can be checked without a network.

fn sample_me() -> Me {
    Me {
        name: "DESK-A".into(),
        id: DeviceId([0x3d; 32]),
        port: 47_480,
        addresses: vec!["192.168.100.20".parse().unwrap(), "2001:db8::8".parse().unwrap()],
        clipboard: true,
        internet: InternetStatus::Off,
    }
}

fn sample(name: &str, byte: u8, ip: &str, status: Status) -> Computer {
    Computer {
        id: DeviceId([byte; 32]),
        name: name.into(),
        addresses: if ip.is_empty() { vec![] } else { vec![format!("{ip}:47480").parse().unwrap()] },
        wake: if status == Status::Paired { Wake::Ready } else { Wake::Unknown },
        status,
        drive: None,
        link: (status == Status::Connected).then_some(Link::Local),
        internet: true,
        version: Some(PeerVersion {
            protocol: otherdesk_core::PROTOCOL_VERSION,
            app: Some(otherdesk_core::VERSION.into()),
        }),
        update: RemoteUpdate::Idle,
        latency: (status == Status::Connected)
            .then_some(Latency { round_trip: Duration::from_micros(2_600), jitter: Duration::from_micros(400) }),
        streaming: None,
        problem: None,
    }
}

fn scene_empty(s: &mut Ui) {
    s.net = Some(Snapshot {
        me: sample_me(),
        computers: vec![],
        clipboard: None,
        settings: Settings::default(),
        watched_by: vec![],
        desktops: vec![],
        can_make_desktops: true,
        browsed_by: vec![],
        can_show_drives: true,
    });
}

fn scene_couldnt_start(s: &mut Ui) {
    s.failed = Some("another copy of Otherdesk is already running on this computer. It may be `otherdesk run` in a terminal, or an Otherdesk started as administrator, with a tray icon of its own. Quit it, then try again".into());
}

fn scene_computers(s: &mut Ui) {
    s.net = Some(Snapshot {
        // OFFICE is on another network.
        me: Me { internet: InternetStatus::Online, ..sample_me() },
        computers: vec![
            Computer {
                drive: Some(DriveState::Ready("Z:".into())),
                streaming: Some(Streaming {
                    latency: Some(Latency { round_trip: Duration::from_millis(9), jitter: Duration::from_millis(2) }),
                    bits_per_second: 18_400_000,
                    received: 60,
                    decoded: 60,
                    pictures_per_second: 60.0,
                    display_p95: Some(Duration::from_millis(12)),
                    skipped: 0,
                    picture: Some((2560, 1440, VideoCodec::Hevc)),
                    format: Some(VideoFormat { codec: VideoCodec::Hevc, full_chroma: true }),
                    target_fps: Some(60),
                    encoder: VideoEngine::Hardware,
                    decoder: VideoEngine::Hardware,
                    ..Streaming::default()
                }),
                ..sample("LAPTOP", 0x51, "192.168.100.31", Status::Connected)
            },
            Computer { wake: Wake::Away, ..sample("MEDIA-PC", 0x62, "", Status::Paired) },
            Computer {
                link: Some(Link::Relay),
                latency: Some(Latency { round_trip: Duration::from_millis(96), jitter: Duration::from_millis(14) }),
                ..sample("OFFICE", 0x95, "", Status::Connected)
            },
            sample("STUDIO", 0x73, "192.168.100.44", Status::Found),
            sample("WORKSTATION", 0x84, "192.168.100.52", Status::Connecting),
        ],
        clipboard: Some(ClipboardActivity {
            what: Copied::Image { width: 1920, height: 1080 },
            from: Some("LAPTOP".into()),
            to: vec![],
            refused: None,
            at: Instant::now(),
        }),
        settings: Settings {
            share_files: true,
            max_files_bytes: Some(1 << 30),
            share_drives: true,
            internet: Some(N0_SERVERS.into()),
            ..Settings::default()
        },
        watched_by: vec!["LAPTOP".into()],
        desktops: vec![
            DesktopView { id: DesktopId("{1}".into()), name: "Desktop 1".into(), current: true, computer: None },
            DesktopView {
                id: DesktopId("{2}".into()),
                name: "LAPTOP".into(),
                current: false,
                computer: Some(DeviceId([0x51; 32])),
            },
        ],
        can_make_desktops: true,
        browsed_by: vec!["LAPTOP".into()],
        can_show_drives: true,
    });
}

/// Paired computers on other versions of Otherdesk: one that can't connect,
/// one older that can, one updating and one that couldn't.
fn scene_other_versions(s: &mut Ui) {
    scene_computers(s);
    let other = |protocol: u16, app: &str| Some(PeerVersion { protocol, app: Some(app.into()) });
    let old = otherdesk_core::PROTOCOL_VERSION - 1;
    if let Some(net) = &mut s.net {
        net.watched_by.clear();
        net.browsed_by.clear();
        net.computers = vec![
            Computer { version: other(old, "0.0.9"), ..sample("LAPTOP", 0x51, "192.168.100.31", Status::Paired) },
            Computer {
                version: other(otherdesk_core::PROTOCOL_VERSION, "0.0.9"),
                ..sample("MEDIA-PC", 0x62, "192.168.100.40", Status::Connected)
            },
            Computer {
                version: other(old, "0.0.9"),
                update: RemoteUpdate::Answered(UpdateReply::Started {
                    from: "0.0.9".into(),
                    to: otherdesk_core::VERSION.into(),
                }),
                ..sample("OFFICE", 0x95, "", Status::Paired)
            },
            Computer {
                version: other(old, "0.0.9"),
                update: RemoteUpdate::Answered(UpdateReply::Refused(
                    "this copy of Otherdesk wasn't installed by its setup, so it doesn't update itself".into(),
                )),
                ..sample("STUDIO", 0x73, "192.168.100.44", Status::Paired)
            },
        ];
    }
}

fn scene_pairing(s: &mut Ui) {
    scene_computers(s);
    if let Some(net) = &mut s.net {
        net.computers[2].status =
            Status::Pairing { code: PairingCode(482_913), confirmed_here: false, confirmed_there: true };
        s.pairing.see(net, Instant::now());
    }
}

/// Another computer asks while the first one's code is being compared.
fn scene_pairing_queue(s: &mut Ui) {
    scene_pairing(s);
    if let Some(net) = &mut s.net {
        net.computers[3].status =
            Status::Pairing { code: PairingCode(107_556), confirmed_here: false, confirmed_there: false };
        s.pairing.see(net, Instant::now());
    }
}

/// A computer that was just declined asks again.
fn scene_pairing_declined(s: &mut Ui) {
    scene_computers(s);
    if let Some(net) = &mut s.net {
        s.pairing.decline(net.computers[3].id, Instant::now());
        net.computers[3].status =
            Status::Pairing { code: PairingCode(107_556), confirmed_here: false, confirmed_there: false };
        s.pairing.see(net, Instant::now());
    }
}

/// Computers that couldn't be paired with, and why.
fn scene_pairing_failed(s: &mut Ui) {
    scene_computers(s);
    if let Some(net) = &mut s.net {
        net.computers[3].problem = Some(Problem::Unreachable);
        net.computers[4] = Computer {
            problem: Some(Problem::Incompatible { protocol: otherdesk_core::PROTOCOL_VERSION - 1 }),
            ..sample("WORKSTATION", 0x84, "192.168.100.52", Status::Found)
        };
    }
}

fn scene_nothing_found(s: &mut Ui) {
    scene_empty(s);
    s.find.looked_long = true;
}

/// An address that didn't answer, with other computers around.
fn scene_connecting_by_address(s: &mut Ui) {
    scene_computers(s);
    s.find.looked_long = true;
    s.find.open = true;
    s.find.address = TextEdit::new("192.168.1.20");
    s.find.trying = Trying::Failed(
        "Nothing answers at 192.168.1.20. Check the address, that Otherdesk is running there, and its firewall.".into(),
    );
}

fn scene_confirm_unpair(s: &mut Ui) {
    scene_computers(s);
    s.confirm = Some(Confirm::Unpair(DeviceId([0x51; 32])));
}

fn scene_confirm_update(s: &mut Ui) {
    scene_other_versions(s);
    s.confirm = Some(Confirm::Update(DeviceId([0x62; 32])));
}

fn scene_error(s: &mut Ui) {
    scene_computers(s);
    s.error = Some(sentence("that computer isn't on the network right now"));
}

fn scene_screen(s: &mut Ui) {
    scene_computers(s);
    s.page = Page::Screen;
    s.service = Some(Service::Missing);
}

fn scene_screen_advanced(s: &mut Ui) {
    scene_screen(s);
    s.advanced = true;
    let net = s.net.as_mut().unwrap();
    let stream = &mut net.settings.stream;
    stream.set_profile(StreamProfile::Gaming);
    stream.fps = FrameRate::Fps120;
    stream.chroma = Chroma::Subsampled;
    stream.acceleration = Acceleration::Disabled;
    stream.codec = Some(VideoCodec::Av1);
    net.computers[0].streaming = None;
}

fn scene_screen_lossless(s: &mut Ui) {
    scene_screen_advanced(s);
    let stream = &mut s.net.as_mut().unwrap().settings.stream;
    stream.quality = StreamQuality::Lossless;
    stream.adaptive = Adaptive::Off;
}

fn scene_screen_details(s: &mut Ui) {
    scene_screen(s);
    let net = s.net.as_mut().unwrap();
    s.diagnostics = Some(net.computers[0].id);
    net.settings.stream.codec = Some(VideoCodec::Av1);
    net.settings.stream.fps = FrameRate::Fps90;
    let sample = net.computers[0].streaming.as_mut().unwrap();
    let ms = |n| Some(Duration::from_millis(n));
    *sample = Streaming {
        decoder: VideoEngine::Mixed,
        skipped: 2,
        pictures_per_second: 58.0,
        fallback: Some("preferred codec unavailable"),
        limited_by: Some("refresh rate"),
        in_flight: Some(2),
        source_interval_p95: ms(17),
        interval_p95: ms(19),
        interval_p99: ms(31),
        capture_p95: ms(6),
        conversion_p95: ms(1),
        encode_p95: ms(4),
        send_p95: ms(2),
        queue_p95: ms(1),
        decode_p95: ms(5),
        decode_conversion_p95: ms(1),
        present_queue_p95: ms(3),
        present_p95: ms(2),
        input_wait_max: ms(1),
        input_p95: Some(Duration::from_micros(400)),
        ..*sample
    };
}

/// Only the screen service answers: no signed-in session or separate network reading.
fn scene_screen_service(s: &mut Ui) {
    scene_screen_details(s);
    let net = s.net.as_mut().unwrap();
    net.watched_by.clear();
    net.browsed_by.clear();
    net.computers =
        vec![Computer { streaming: net.computers[0].streaming, ..sample("LAPTOP", 0x51, "", Status::Paired) }];
}

/// Screen and file sharing paused, nobody using this computer.
fn scene_paused(s: &mut Ui) {
    scene_computers(s);
    s.paused = Some(Shared { screen: true, copied_files: true, drives: true });
    if let Some(net) = &mut s.net {
        net.watched_by.clear();
        net.browsed_by.clear();
        net.settings =
            Settings { share_screen: false, share_files: false, share_drives: false, ..net.settings.clone() };
    }
}

fn scene_paused_screen(s: &mut Ui) {
    scene_paused(s);
    s.page = Page::Screen;
}

fn scene_paused_files(s: &mut Ui) {
    scene_paused(s);
    s.page = Page::Files;
}

fn scene_clipboard(s: &mut Ui) {
    scene_computers(s);
    s.page = Page::Clipboard;
}

fn scene_files(s: &mut Ui) {
    scene_computers(s);
    s.page = Page::Files;
}

fn scene_this_computer(s: &mut Ui) {
    scene_computers(s);
    s.page = Page::ThisComputer;
}

/// The internet off, as it is until turned on: the paired computers on
/// other networks aren't reached.
fn scene_internet_off(s: &mut Ui) {
    scene_computers(s);
    if let Some(net) = &mut s.net {
        net.settings.internet = None;
        net.me.internet = InternetStatus::Off;
        net.computers[2] = Computer { wake: Wake::Away, ..sample("OFFICE", 0x95, "", Status::Paired) };
    }
}

/// A relay of one's own that doesn't answer, and another address typed
/// in its place.
fn scene_internet_relay(s: &mut Ui) {
    scene_this_computer(s);
    s.relay = TextEdit::new("relay.example.com");
    if let Some(net) = &mut s.net {
        net.settings.internet = Some("https://relay.example.org/".into());
        net.me.internet = InternetStatus::Unreachable("can't reach relay.example.org".into());
    }
}

/// "Your own relay" chosen, and no address in use yet.
fn scene_internet_relay_new(s: &mut Ui) {
    scene_this_computer(s);
    s.own_relay = true;
}

/// The internet on, and a paired computer that never said how to reach it
/// there: it is looked for at their meeting point.
fn scene_internet_away(s: &mut Ui) {
    scene_computers(s);
    if let Some(net) = &mut s.net {
        net.computers[1].internet = false;
    }
}

fn sample_release() -> Release {
    Release {
        version: "0.2.0".into(),
        page: format!("{}/releases/tag/v0.2.0", otherdesk_update::REPOSITORY),
        setup: None,
    }
}

fn scene_update_ready(s: &mut Ui) {
    scene_computers(s);
    s.update = UpdateState {
        automatic: true,
        checked: true,
        release: Some(sample_release()),
        download: Download::Ready { path: "Otherdesk-0.2.0-x64-setup.exe".into(), sha256: String::new() },
        ..UpdateState::default()
    };
}

fn scene_update_available(s: &mut Ui) {
    scene_computers(s);
    s.page = Page::ThisComputer;
    s.update = UpdateState { checked: true, release: Some(sample_release()), ..UpdateState::default() };
}

fn scene_whats_new(s: &mut Ui) {
    scene_computers(s);
    s.whats_new = true;
}
