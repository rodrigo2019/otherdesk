//! Otherdesk's desktop app: an icon in the system tray and a window to find,
//! pair and manage the computers it works with.
//!
//! Closing the window keeps Otherdesk running in the tray; "Quit" in the tray
//! menu ends it.
//!
//! ```sh
//! cargo run -p otherdesk-app                                                   # tray + window
//! cargo run -p otherdesk-app -- --tray                                         # tray only (starting with Windows)
//! cargo run -p otherdesk-app -- --list-scenes                                  # sample states
//! cargo run -p otherdesk-app -- --snap target/ui.png --scene pairing --scale 2 # render headless
//! ```

#![forbid(unsafe_code)]
// No console window next to the app in release builds; debug builds keep it
// for logs and the headless tooling.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icons;
mod pages;
mod shell;
mod theme;
mod whats_new;
mod widgets;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use otherdesk_core::{
    Acceleration, Adaptive, Chroma, ClipboardActivity, Computer, Copied, DesktopId, DesktopView, DeviceId, DriveState,
    Engine, Event, FrameRate, InternetStatus, Latency, Link, Me, N0_SERVERS, Node, NodeConfig, PairingCode,
    PeerVersion, RemoteUpdate, Settings, Snapshot, Status, StreamProfile, StreamQuality, Streaming, UpdateReply,
    Updater, VideoCodec, VideoFormat, Wake,
};
use otherdesk_update::{Download, Release, State as UpdateState, Updates};
use rune::{
    App, AppHandle, AppSpec, Key, KeyEvent, Pixels, TextEdit, Titlebar, Tray, TrayError, TrayEvent, TrayIcon, TrayItem,
    TraySpec, Tx, WindowBackdrop, WindowOptions,
};

use shell::{Page, TITLEBAR_HEIGHT};

struct Ui {
    node: Option<Node>,
    net: Option<Snapshot>,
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
    /// For work done away from the window, like waiting for Windows to ask
    /// about the service.
    handle: Option<AppHandle<Ui>>,
    /// Checking GitHub for a newer Otherdesk; `None` in sample scenes.
    updates: Option<Updates>,
    /// What the checks last found.
    update: UpdateState,
    /// What's New is open in the sheet: once after an update, or from This
    /// computer.
    whats_new: bool,
    /// This version's release notes, read once from the built-in file.
    notes: Option<whats_new::Release>,
    /// A sample scene (`--scene`, `--snap`): nothing it does is saved.
    sample: bool,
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
            node: None,
            net: None,
            error: None,
            logo: logo(),
            page: Page::Overview,
            advanced: false,
            diagnostics: None,
            own_relay: false,
            relay: TextEdit::new(""),
            focused: true,
            service: None,
            handle: None,
            updates: None,
            update: UpdateState::default(),
            whats_new: false,
            notes: whats_new::notes_for(whats_new::VERSION),
            sample: std::env::args().any(|a| a == "--scene" || a == "--snap"),
        }
    }

    /// "Restart to update": starts the downloaded setup and quits, so it can
    /// replace this app. Windows asks first; setup starts Otherdesk again.
    fn restart_to_update(&mut self) {
        let (Some(updates), Some(handle)) = (self.updates.clone(), self.handle.clone()) else { return };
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
        let Some(handle) = self.handle.clone() else { return };
        self.service = Some(Service::Busy);
        self.error = None;
        std::thread::spawn(move || {
            let result = change_service(install);
            handle.update(move |s: &mut Ui, _| {
                s.service = Service::now();
                if let Err(e) = result {
                    s.error = Some(e);
                }
            });
        });
    }

    fn refresh(&mut self) {
        if let Some(node) = &self.node {
            self.net = Some(node.snapshot());
        }
    }

    /// Asks paired computer `id` to update itself, away from the window:
    /// its row says how that goes.
    fn update_remote(&mut self, id: DeviceId) {
        let Some(node) = self.node.clone() else { return };
        std::thread::spawn(move || {
            // Its row shows the answer, or why it couldn't be asked.
            let _ = node.update_remote(id);
        });
    }

    fn with_node(&mut self, f: impl FnOnce(&Node) -> Result<(), otherdesk_core::Error>) {
        if let Some(node) = &self.node
            && let Err(e) = f(node)
        {
            self.error = Some(e.to_string());
        }
    }

    /// Reaches paired computers over the internet through `server` (a
    /// relay's address, or [`N0_SERVERS`]), or only on the local network
    /// with `None`.
    fn set_internet(&mut self, server: Option<String>) {
        self.with_node(|n| n.set_settings(Settings { internet: server, ..n.settings() }));
    }

    /// "Your own relay": through the address typed, once there is one.
    /// Until then nothing else is used in its place.
    fn use_own_relay(&mut self) {
        self.own_relay = true;
        let typed = self.relay.text.trim().to_owned();
        self.set_internet((!typed.is_empty()).then_some(typed));
    }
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
/// closes What's New.
fn on_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Command('w') => tx.close_window(),
        Key::Command('q') => tx.quit(),
        Key::Command(c @ '1'..='5') => {
            s.page = Page::ALL[c as usize - '1' as usize];
            if s.whats_new {
                whats_new::close(s);
            }
        }
        Key::Escape if s.whats_new => whats_new::close(s),
        _ => return false,
    }
    true
}

fn main() {
    // The window and the taskbar show the icon `build.rs` puts in the .exe.
    #[cfg(windows)]
    rune::set_app_icon_resource(APP_ICON_ID);

    let app = App::new(AppSpec::<Ui> {
        on_key: Some(on_key),
        scenes: &[
            ("empty", scene_empty),
            ("computers", scene_computers),
            ("pairing", scene_pairing),
            ("screen", scene_screen),
            ("screen-advanced", scene_screen_advanced),
            ("screen-details", scene_screen_details),
            ("screen-service", scene_screen_service),
            ("screen-lossless", scene_screen_lossless),
            ("clipboard", scene_clipboard),
            ("files", scene_files),
            ("this-computer", scene_this_computer),
            ("internet-off", scene_internet_off),
            ("internet-relay", scene_internet_relay),
            ("internet-away", scene_internet_away),
            ("other-versions", scene_other_versions),
            ("update-ready", scene_update_ready),
            ("update-available", scene_update_available),
            ("whats-new", scene_whats_new),
        ],
        families: theme::ty::FAMILIES,
        min_size: Some((640.0, 480.0)),
        ..AppSpec::new("Otherdesk", (940.0, 660.0), Ui::new, shell::view)
    })
    // Windows 11 draws Mica behind the sidebar and the titlebar; elsewhere the
    // window paints its own background.
    .window_options(WindowOptions { transparent: true, ..Default::default() })
    .window_backdrop(WindowBackdrop::Mica)
    .on_focus(|s, focused, _| s.focused = focused)
    // Our own titlebar in place of Windows': the view draws it, Rune adds the
    // caption buttons and keeps snap layouts, resizing and the window menu.
    .titlebar(Titlebar::new(TITLEBAR_HEIGHT))
    .keep_running();

    // The tray must outlive `app.run()`: dropping it removes the icon.
    let tray: Arc<Mutex<Option<Tray>>> = Arc::new(Mutex::new(None));
    // Started after the first frame so the window shows at once. Rune skips
    // `on_ready` in headless runs, so those touch neither the network nor the tray.
    // A sample scene opened in a real window stays a sample: no network to
    // overwrite it and no second tray icon next to a running Otherdesk.
    let sample = std::env::args().any(|a| a == "--scene");
    // Started with Windows: only the tray icon, until it's clicked or a
    // computer asks to pair.
    let tray_only = std::env::args().any(|a| a == "--tray");
    let handle = app.handle();
    let slot = tray.clone();
    let app = app.on_ready(move |_| {
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        if sample || slot.is_some() {
            return;
        }
        // Before the node starts: on a first launch it creates the identity
        // that tells a first install from an update.
        if whats_new::decide(&otherdesk_core::default_home()) {
            handle.update(|s: &mut Ui, _| s.whats_new = true);
        }
        match make_tray(handle.clone()) {
            Ok(t) => {
                *slot = Some(t);
                if tray_only {
                    handle.close();
                }
            }
            Err(err) => eprintln!("otherdesk: no tray icon: {err}"),
        }
        let updates = start_updates(handle.clone());
        start_node(handle.clone(), updates);
    });

    app.run();
    drop(tray.lock().unwrap_or_else(|e| e.into_inner()).take());
}

fn start_node(handle: AppHandle<Ui>, updates: Updates) {
    let me = handle.clone();
    handle.update(move |s: &mut Ui, _| {
        s.handle = Some(me);
        s.service = Service::now();
    });
    let events = handle.clone();
    let notify = move |event: Event| {
        if let Event::PairingRequested { .. } = event {
            events.open();
        }
        events.update(|s: &mut Ui, _| s.refresh());
    };
    let config = NodeConfig { updater: Some(updater(handle.clone(), updates)), ..NodeConfig::default() };
    match Node::start(config, notify) {
        Ok(node) => handle.update(move |s: &mut Ui, _| {
            // The relay in use shows where it is typed.
            if let Some(relay) = node.settings().internet.filter(|server| server != N0_SERVERS) {
                s.relay = TextEdit::new(relay_as_typed(&relay));
            }
            s.node = Some(node);
            s.refresh();
        }),
        Err(e) => {
            let message = format!("Otherdesk couldn't start: {e}");
            handle.update(move |s: &mut Ui, _| s.error = Some(message));
        }
    }
}

/// What a paired computer asking for the newest Otherdesk gets: the newer
/// one downloaded and its setup started at once, as "Restart to update"
/// does (Windows asks the person here first). Where the Otherdesk service
/// runs, it is asked instead, and updates with nobody here.
fn updater(handle: AppHandle<Ui>, updates: Updates) -> Updater {
    // The handle is used from the connection's thread; a mutex makes it shareable.
    let handle = Mutex::new(handle);
    Arc::new(move |who: &str| {
        let handle = handle.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let current = otherdesk_core::VERSION.to_owned();
        let asked = updates.update_now(move |started| match started {
            Ok(()) => handle.quit(),
            Err(e) => {
                let message = format!("Couldn't update Otherdesk: {e}.");
                handle.update(move |s: &mut Ui, _| s.error = Some(message));
            }
        });
        let reply = match asked {
            Ok(Some(release)) => UpdateReply::Started { from: current, to: release.version },
            Ok(None) => UpdateReply::UpToDate { version: current },
            Err(e) => UpdateReply::Refused(e.to_string()),
        };
        eprintln!("otherdesk: {who} asked for the newest Otherdesk: {reply:?}");
        reply
    })
}

/// Asks GitHub for a newer Otherdesk now and then, in the background.
fn start_updates(handle: AppHandle<Ui>) -> Updates {
    // The handle is used from the checking thread; a mutex makes it shareable.
    let notify = Mutex::new(handle.clone());
    let updates = Updates::start(&otherdesk_core::default_home(), move |state| {
        notify.lock().unwrap_or_else(|e| e.into_inner()).update(move |s: &mut Ui, _| s.update = state);
    });
    let kept = updates.clone();
    handle.update(move |s: &mut Ui, _| {
        s.update = kept.state();
        s.updates = Some(kept);
    });
    updates
}

fn make_tray(handle: AppHandle<Ui>) -> Result<Tray, TrayError> {
    let spec = TraySpec::new("io.github.otherdesk", "Otherdesk", tray_icon()?).tooltip("Otherdesk").menu(vec![
        TrayItem::action("open", "Open Otherdesk"),
        TrayItem::Separator,
        TrayItem::action("quit", "Quit"),
    ]);
    Tray::new(spec, move |event| match event {
        TrayEvent::Activate { token: Some(token) } => handle.activate(token),
        TrayEvent::Activate { token: None } => handle.open(),
        TrayEvent::Menu(id) if id == "open" => handle.open(),
        TrayEvent::Menu(id) if id == "quit" => handle.quit(),
        _ => {}
    })
}

/// The logo at every size a tray asks for: 16 to 32 px for Windows at 100 to
/// 200 % scaling, 22 and 44 px for the macOS menu bar. Drawn by
/// `assets/brand/generate.py`.
const TRAY_PNGS: [&[u8]; 6] = [
    include_bytes!("../../../assets/brand/png/otherdesk-16.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-20.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-22.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-24.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-32.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-44.png"),
];

/// The logo for the titlebar: the 64 px drawing, sharp up to 3× scaling.
fn logo() -> Pixels {
    const PNG: &[u8] = include_bytes!("../../../assets/brand/png/otherdesk-64.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let decoded = decoder.read_info().ok().and_then(|mut reader| {
        let mut buf = vec![0; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut buf).ok()?;
        buf.truncate(info.buffer_size());
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect(),
            _ => return None,
        };
        Some(Pixels::from_rgba(info.width, info.height, rgba))
    });
    // The file is built in, so this only fails if it's replaced by a broken one.
    decoded.unwrap_or_default()
}

/// The id `build.rs` gives the .exe's icon resource.
#[cfg(windows)]
const APP_ICON_ID: u16 = 1;

fn tray_icon() -> Result<TrayIcon, TrayError> {
    let mut icon = TrayIcon::from_png(TRAY_PNGS[0])?;
    for png in &TRAY_PNGS[1..] {
        icon = icon.with_representation(TrayIcon::from_png(png)?);
    }
    // A template icon lets macOS tint it for light and dark menu bars.
    Ok(icon.template(true))
}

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
                    encoder: Engine::Hardware,
                    decoder: Engine::Hardware,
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
    }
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
        decoder: Engine::Mixed,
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
    s.own_relay = true;
    s.relay = TextEdit::new("relay.example.com");
    if let Some(net) = &mut s.net {
        net.settings.internet = Some("https://relay.example.org/".into());
        net.me.internet = InternetStatus::Unreachable("can't reach relay.example.org".into());
    }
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
