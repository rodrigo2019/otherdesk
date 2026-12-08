//! Otherdesk's desktop app: an icon in the system tray and a window to find,
//! pair and manage the computers it works with.
//!
//! Closing the window keeps Otherdesk running in the tray; "Quit" in the tray
//! menu ends it.
//!
//! ```sh
//! cargo run -p otherdesk-app                                                   # tray + window
//! cargo run -p otherdesk-app -- --list-scenes                                  # sample states
//! cargo run -p otherdesk-app -- --snap target/ui.png --scene pairing --scale 2 # render headless
//! ```

#![forbid(unsafe_code)]
// No console window next to the app in release builds; debug builds keep it
// for logs and the headless tooling.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use otherdesk_core::{
    ClipboardActivity, Computer, Copied, DesktopId, DesktopView, DeviceId, DriveState, Event, Me, Node, NodeConfig,
    PairingCode, Settings, Snapshot, Status, StreamQuality, StreamSettings, VideoCodec,
};
use rune::tok::{self, radius, space, type_};
use rune::{
    App, AppHandle, AppSpec, Color, Cx, El, Key, KeyEvent, Pixels, ScrollSpec, TextStyle, Titlebar, Tray, TrayError,
    TrayEvent, TrayIcon, TrayItem, TraySpec, Tx, col, el, row, text,
};

struct Ui {
    node: Option<Node>,
    net: Option<Snapshot>,
    error: Option<String>,
    /// The logo in the window's own titlebar, decoded once.
    logo: Pixels,
}

impl Ui {
    fn new() -> Self {
        Ui { node: None, net: None, error: None, logo: logo() }
    }

    fn refresh(&mut self) {
        if let Some(node) = &self.node {
            self.net = Some(node.snapshot());
        }
    }

    fn with_node(&mut self, f: impl FnOnce(&Node) -> Result<(), otherdesk_core::Error>) {
        if let Some(node) = &self.node
            && let Err(e) = f(node)
        {
            self.error = Some(e.to_string());
        }
    }
}

const CODE_STYLE: TextStyle = TextStyle::new(30.0, 600.0);

/// The window draws its own titlebar instead of Windows' (see `main`), this
/// many points tall, with the caption buttons Rune draws at its trailing end.
const TITLEBAR_HEIGHT: f32 = 40.0;

fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let insets = cx.chrome_insets();
    cx.caption_color(t.text);
    col().key("window").w_full().h_full().fill(t.bg).child(titlebar(s, insets, t)).child(
        col().key("page/scroll").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default()).child(page(s, t, dark)),
    )
}

/// The band at the top of the window: drags it, double-click maximizes,
/// right-click opens the window menu, with Otherdesk's logo and name in it.
fn titlebar(s: &Ui, insets: rune::ChromeInsets, t: tok::Theme) -> El {
    row()
        .key("titlebar")
        .w_full()
        .h(TITLEBAR_HEIGHT)
        .pl(insets.leading + space::S6)
        .pr(insets.trailing + space::S6)
        .gap(space::S2)
        .center_y()
        .fill(t.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.card_border)
        .window_drag()
        .child(el().key("logo").size(18.0, 18.0).pixels(&s.logo).a11y_hidden())
        .child(text("Otherdesk").key("title").font(type_::LABEL).color(t.text))
}

fn page(s: &Ui, t: tok::Theme, dark: bool) -> El {
    let mut page = col().key("page").w_full().px(space::S6).py(space::S6).gap(space::S6).child(
        text("Turn a virtual desktop into another computer.").key("tagline").font(type_::BODY).color(t.text_secondary),
    );
    if let Some(error) = &s.error {
        page =
            page.child(text(error.clone()).key("error").w_full().wrap().font(type_::BODY).color(tok::accent(3, dark)));
    }
    let Some(net) = &s.net else {
        return page.child(text("Starting…").font(type_::BODY).color(t.text_secondary));
    };

    for c in net.computers.iter() {
        if let Status::Pairing { code, confirmed_here, .. } = c.status {
            page = page.child(pairing_card(c, code, confirmed_here, t, dark));
        }
    }

    let paired: Vec<El> = net
        .computers
        .iter()
        .filter(|c| c.status.is_paired())
        .map(|c| {
            let (dot, status) = match c.status {
                Status::Connected => (tok::accent(4, dark), "Connected"),
                _ if c.addresses.is_empty() => (t.text_secondary.alpha(0.5), "Not on the network"),
                _ => (t.text_secondary.alpha(0.5), "Not connected"),
            };
            let id = c.id;
            computer_row(
                c,
                t,
                row()
                    .gap(space::S2)
                    .center_y()
                    .child(el().size(8.0, 8.0).radius(4.0).fill(dot))
                    .child(text(status).font(type_::BODY).color(t.text_secondary)),
                button(&format!("unpair/{}", id.to_hex()), "Unpair", false, t, dark, move |s, _| {
                    s.with_node(|n| n.unpair(id))
                }),
            )
        })
        .collect();
    page = page.child(section(
        "paired",
        "Paired computers",
        t,
        paired,
        "None yet. Pair with a computer on this network below.",
    ));
    page = page.child(clipboard_section(net, t, dark));
    page = page.child(screen_section(net, t, dark));
    page = page.child(stream_section(&net.settings.stream, t, dark));
    page = page.child(files_section(net, t, dark));

    let nearby: Vec<El> = net
        .computers
        .iter()
        .filter(|c| matches!(c.status, Status::Found | Status::Connecting))
        .map(|c| {
            let id = c.id;
            let action = if c.status == Status::Connecting {
                text("Connecting…").font(type_::BODY).color(t.text_secondary)
            } else {
                button(&format!("pair/{}", id.to_hex()), "Pair", true, t, dark, move |s, _| s.with_node(|n| n.pair(id)))
            };
            let addr = c.addresses.first().map(|a| a.ip().to_string()).unwrap_or_default();
            computer_row(c, t, text(addr).font(type_::BODY).color(t.text_secondary), action)
        })
        .collect();
    page =
        page.child(section("nearby", "On this network", t, nearby, "Looking for other computers running Otherdesk…"));

    page.child(this_computer(&net.me, t))
}

/// "Pair with X?" with the code to compare and the buttons.
fn pairing_card(c: &Computer, code: PairingCode, confirmed_here: bool, t: tok::Theme, dark: bool) -> El {
    let id = c.id;
    let key = id.to_hex();
    let message = if confirmed_here {
        format!("Waiting for {} to confirm…", c.name)
    } else {
        format!("Check that {} shows the same code, then confirm on both computers.", c.name)
    };
    let mut actions = row().gap(space::S2);
    if !confirmed_here {
        actions = actions.child(button(&format!("confirm/{key}"), "Codes match", true, t, dark, move |s, _| {
            s.with_node(|n| {
                n.confirm(id);
                Ok(())
            })
        }));
    }
    actions = actions.child(button(&format!("reject/{key}"), "Cancel", false, t, dark, move |s, _| {
        s.with_node(|n| {
            n.reject(id);
            Ok(())
        })
    }));
    col()
        .key(format!("pairing/{key}"))
        .role("group")
        .label(format!("Pair with {}", c.name))
        .w_full()
        .px(space::S3)
        .py(space::S3)
        .gap(space::S2)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.5, tok::accent(0, dark))
        .child(text(format!("Pair with {}?", c.name)).font(type_::TITLE).color(t.text))
        .child(text(message).w_full().wrap().font(type_::BODY).color(t.text_secondary))
        .child(text(code.to_string()).key(format!("pairing/{key}/code")).font(CODE_STYLE).color(t.text))
        .child(actions)
}

/// What sharing the clipboard does, and the last copy that went across.
fn clipboard_section(net: &Snapshot, t: tok::Theme, dark: bool) -> El {
    let line = |key: &'static str, s: String, color| text(s).key(key).w_full().wrap().font(type_::BODY).color(color);
    let mut rows = Vec::new();
    if !net.me.clipboard {
        rows.push(line("clipboard/off", "This computer's clipboard can't be shared.".into(), t.text_secondary));
        return section("clipboard", "Clipboard", t, rows, "");
    }
    let settings = &net.settings;
    rows.push(line(
        "clipboard/how",
        if settings.share_files {
            "Copy text, an image, files or folders here and paste them on any paired computer that's connected."
        } else {
            "Copy text or an image here and paste it on any paired computer that's connected."
        }
        .into(),
        t.text_secondary,
    ));
    if let Some(last) = &net.clipboard {
        let what = match (&last.from, &last.refused) {
            (Some(from), None) => format!("Last: {} from {from}", last.what),
            (None, None) => format!("Last: {} sent to {}", last.what, last.to.join(", ")),
            (Some(from), Some(why)) => format!("Last: {} from {from} wasn't pasted: {why}", last.what),
            (None, Some(why)) => format!("Last: {} wasn't sent: {why}", last.what),
        };
        rows.push(line("clipboard/last", what, t.text));
    }

    let files_on = settings.share_files;
    rows.push(setting_row(
        "files",
        "Share files and folders",
        t,
        vec![button("files/toggle", if files_on { "On" } else { "Off" }, files_on, t, dark, move |s, _| {
            s.with_node(|n| n.set_settings(Settings { share_files: !files_on, ..n.settings() }))
        })],
    ));
    if files_on {
        const LIMITS: [(&str, Option<u64>); 4] =
            [("No limit", None), ("100 MB", Some(100 << 20)), ("1 GB", Some(1 << 30)), ("10 GB", Some(10 << 30))];
        let choices: Vec<El> = LIMITS
            .iter()
            .map(|&(label, max)| {
                let key = format!("limit/{}", max.unwrap_or(0));
                button(&key, label, settings.max_files_bytes == max, t, dark, move |s, _| {
                    s.with_node(|n| n.set_settings(Settings { max_files_bytes: max, ..n.settings() }))
                })
            })
            .collect();
        let mut buttons = row().gap(space::S2);
        for c in choices {
            buttons = buttons.child(c);
        }
        rows.push(
            col()
                .key("setting/limit")
                .w_full()
                .gap(space::S2)
                .child(text("Largest copy of files to send or accept").font(type_::LABEL).color(t.text))
                .child(buttons),
        );
    }
    section("clipboard", "Clipboard", t, rows, "")
}

/// Sharing this screen, and which virtual desktop shows which computer.
fn screen_section(net: &Snapshot, t: tok::Theme, dark: bool) -> El {
    let line = |key: &'static str, s: String, color| text(s).key(key).w_full().wrap().font(type_::BODY).color(color);
    let mut rows = Vec::new();
    let shared = net.settings.share_screen;
    rows.push(setting_row(
        "screen",
        "Let paired computers see this screen",
        t,
        vec![button("screen/toggle", if shared { "On" } else { "Off" }, shared, t, dark, move |s, _| {
            s.with_node(|n| n.set_settings(Settings { share_screen: !shared, ..n.settings() }))
        })],
    ));
    if !net.watched_by.is_empty() {
        rows.push(line("screen/watched", format!("Seen now by {}", net.watched_by.join(", ")), tok::accent(4, dark)));
    }

    if net.desktops.is_empty() {
        rows.push(line(
            "desktops/none",
            "Virtual desktops aren't available on this computer.".into(),
            t.text_secondary,
        ));
        return section("screen", "Screen", t, rows, "");
    }
    let paired: Vec<&Computer> = net.computers.iter().filter(|c| c.status.is_paired()).collect();
    if net.can_make_desktops {
        if paired.is_empty() {
            return section("screen", "Screen", t, rows, "");
        }
        rows.push(line(
            "desktops/how",
            "Give a paired computer a desktop of its own, then switch to it with Ctrl+Win+→ to see its screen.".into(),
            t.text_secondary,
        ));
        for c in &paired {
            let computer = c.id;
            let key = computer.to_hex();
            let (detail, action) = match net.desktops.iter().find(|d| d.computer == Some(computer)) {
                Some(d) => {
                    let id = d.id.clone();
                    let detail = if d.current {
                        "Its desktop is showing".to_owned()
                    } else {
                        format!("On desktop \"{}\"", d.name)
                    };
                    (
                        detail,
                        button(&format!("desktop/remove/{key}"), "Remove desktop", false, t, dark, move |s, _| {
                            s.with_node(|n| n.remove_desktop(&id))
                        }),
                    )
                }
                None => (
                    "No desktop yet".to_owned(),
                    button(&format!("desktop/make/{key}"), "Make a desktop", true, t, dark, move |s, _| {
                        s.with_node(|n| n.make_desktop(computer).map(|_| ()))
                    }),
                ),
            };
            rows.push(computer_row(c, t, text(detail).font(type_::BODY).color(t.text_secondary), action));
        }
        return section("screen", "Screen", t, rows, "");
    }

    // This Windows doesn't let us make desktops: people make them and pick
    // which computer each shows.
    rows.push(line(
        "desktops/how",
        "Pick a desktop to show another computer's screen. Make a new desktop with Ctrl+Win+D and name it in Task View (Win+Tab)."
            .into(),
        t.text_secondary,
    ));
    for d in &net.desktops {
        let mut choices = row().gap(space::S2).wrap();
        let id = d.id.clone();
        choices =
            choices.child(button(&format!("desktop/{}/none", d.id.0), "Normal", d.computer.is_none(), t, dark, {
                let id = id.clone();
                move |s, _| s.with_node(|n| n.set_desktop(&id, None))
            }));
        for c in &paired {
            let (id, computer) = (id.clone(), c.id);
            let key = format!("desktop/{}/{}", d.id.0, computer.to_hex());
            choices = choices.child(button(&key, &c.name, d.computer == Some(computer), t, dark, move |s, _| {
                s.with_node(|n| n.set_desktop(&id, Some(computer)))
            }));
        }
        let name = if d.current { format!("{} (you're on it)", d.name) } else { d.name.clone() };
        rows.push(
            col()
                .key(format!("desktop/{}", d.id.0))
                .w_full()
                .gap(space::S2)
                .child(text(name).font(type_::LABEL).color(t.text))
                .child(choices),
        );
    }
    section("screen", "Screen", t, rows, "")
}

/// Letting paired computers open this one's files, and theirs in This PC.
fn files_section(net: &Snapshot, t: tok::Theme, dark: bool) -> El {
    let line = |key: &'static str, s: String, color| text(s).key(key).w_full().wrap().font(type_::BODY).color(color);
    let mut rows = Vec::new();
    let shared = net.settings.share_drives;
    rows.push(setting_row(
        "drives",
        "Let paired computers open this computer's files",
        t,
        vec![button("drives/toggle", if shared { "On" } else { "Off" }, shared, t, dark, move |s, _| {
            s.with_node(|n| n.set_settings(Settings { share_drives: !shared, ..n.settings() }))
        })],
    ));
    if shared {
        rows.push(line(
            "drives/what",
            "They can open, change and delete anything you can on this computer.".into(),
            t.text_secondary,
        ));
    }
    if !net.browsed_by.is_empty() {
        rows.push(line("drives/open", format!("Open now on {}", net.browsed_by.join(", ")), tok::accent(4, dark)));
    }

    if !net.can_show_drives {
        rows.push(line("drives/none", "Other computers' files can't be shown on this one.".into(), t.text_secondary));
        return section("files", "Files", t, rows, "");
    }
    for c in net.computers.iter().filter(|c| c.status == Status::Connected) {
        let computer = c.id;
        let key = computer.to_hex();
        let (detail, action) = match &c.drive {
            None => ("Doesn't share its files".to_owned(), None),
            Some(DriveState::Opening) => ("Adding it to This PC…".to_owned(), None),
            Some(DriveState::Ready(path)) => (
                format!("In This PC as {path}"),
                Some(button(&format!("drive/open/{key}"), "Open", true, t, dark, move |s, _| {
                    s.with_node(|n| n.show_drive(computer))
                })),
            ),
            Some(DriveState::Failed(why)) => {
                let hint = if why.contains("WinFsp") { ": install it from winfsp.dev, then try again" } else { "" };
                (
                    format!("Can't show its files: {why}{hint}"),
                    Some(button(&format!("drive/retry/{key}"), "Try again", false, t, dark, move |s, _| {
                        s.with_node(|n| n.show_drive(computer))
                    })),
                )
            }
        };
        let detail = text(detail).w_full().wrap().font(type_::BODY).color(t.text_secondary);
        rows.push(computer_row(c, t, detail, action.unwrap_or_else(el)));
    }
    section("files", "Files", t, rows, "")
}

/// How the screens of other computers are streamed to this one: asked of
/// the other computer each time a stream starts, so a change shows at once.
fn stream_section(stream: &StreamSettings, t: tok::Theme, dark: bool) -> El {
    let stream = *stream;
    let pick = move |key: String, label: &str, chosen: StreamSettings| {
        button(&key, label, stream == chosen, t, dark, move |s, _| {
            s.with_node(|n| n.set_settings(Settings { stream: chosen, ..n.settings() }))
        })
    };
    let mut rows = Vec::new();

    let quality = [
        ("max", "Best (LAN)", StreamQuality::Max),
        ("balanced", "Balanced", StreamQuality::Balanced),
        ("saver", "Data saver", StreamQuality::Saver),
        ("lossless", "Lossless", StreamQuality::Lossless),
    ]
    .into_iter()
    .map(|(key, label, quality)| pick(format!("quality/{key}"), label, StreamSettings { quality, ..stream }))
    .collect();
    let about = match stream.quality {
        StreamQuality::Max => {
            "As sharp as this screen, every pixel's own color, 60 pictures a second. For a wired network: about 50 Mbit/s while text scrolls."
        }
        StreamQuality::Balanced => "Sharp text with less data: about 20 Mbit/s while text scrolls.",
        StreamQuality::Saver => {
            "For a slow or far network (a VPN, the internet): 30 pictures a second, a few Mbit/s. Text sharpens when the screen stops changing."
        }
        StreamQuality::Lossless => {
            "Every pixel exactly as on the other screen, moving or still: no video at all. Only for a wired gigabit network, up to about 300 Mbit/s while the whole screen scrolls."
        }
    };
    rows.push(choices("quality", "Quality", Some(about), quality, t));

    let latency = [("Lowest", 1), ("Normal", 2), ("Smoothest", 3)]
        .into_iter()
        .map(|(label, in_flight)| pick(format!("latency/{in_flight}"), label, StreamSettings { in_flight, ..stream }))
        .collect();
    let about = match stream.in_flight {
        1 => "Each picture shows as soon as possible; motion may stutter if the network or decoder lags.",
        2 => "One picture can wait while the next is sent.",
        _ => "Two pictures can wait: smoothest motion, a little more delay.",
    };
    rows.push(choices("latency", "Delay", Some(about), latency, t));

    let resolution = [("match", "Match this screen", true), ("keep", "Keep theirs", false)]
        .into_iter()
        .map(|(key, label, match_resolution)| {
            pick(format!("resolution/{key}"), label, StreamSettings { match_resolution, ..stream })
        })
        .collect();
    let about = if stream.match_resolution {
        "While its screen shows here, the other computer switches to the display mode closest to this screen, and back after: every pixel sent is one here, with no black bars."
    } else {
        "The other computer keeps its own resolution; its picture is made smaller to fit this screen if it has to."
    };
    rows.push(choices("resolution", "Resolution", Some(about), resolution, t));

    let codec = [
        ("auto", "Automatic", None),
        ("h264", "H.264", Some(VideoCodec::H264)),
        ("hevc", "HEVC", Some(VideoCodec::Hevc)),
        ("av1", "AV1", Some(VideoCodec::Av1)),
    ]
    .into_iter()
    .map(|(key, label, codec)| pick(format!("codec/{key}"), label, StreamSettings { codec, ..stream }))
    .collect();
    let about = match stream.codec {
        None | Some(VideoCodec::H264) => "H.264 works everywhere and its decoder shows each picture at once.",
        Some(VideoCodec::Hevc) => "HEVC needs less data, but its decoder holds each picture back by one.",
        Some(VideoCodec::Av1) => "AV1 needs the least data, but encodes slower. H.264 is used where it's missing.",
        Some(VideoCodec::Lossless) => "",
    };
    // Lossless pictures aren't video: no codec to pick.
    if stream.quality != StreamQuality::Lossless {
        rows.push(choices("codec", "Codec", Some(about), codec, t));
    }
    section("stream", "Streaming other screens here", t, rows, "")
}

/// A label, a row of buttons to choose from, and what the choice means.
fn choices(key: &'static str, label: &'static str, about: Option<&'static str>, buttons: Vec<El>, t: tok::Theme) -> El {
    let mut r = row().gap(space::S2).wrap();
    for b in buttons {
        r = r.child(b);
    }
    let mut c = col()
        .key(format!("setting/{key}"))
        .w_full()
        .gap(space::S2)
        .child(text(label).font(type_::LABEL).color(t.text))
        .child(r);
    if let Some(about) = about {
        c = c.child(text(about).key(format!("{key}/about")).w_full().wrap().font(type_::BODY).color(t.text_secondary));
    }
    c
}

fn setting_row(key: &'static str, label: &'static str, t: tok::Theme, controls: Vec<El>) -> El {
    let mut r = row().key(format!("setting/{key}")).w_full().gap(space::S2).center_y();
    r = r.child(text(label).font(type_::LABEL).color(t.text).grow(1.0));
    for c in controls {
        r = r.child(c);
    }
    r
}

fn this_computer(me: &Me, t: tok::Theme) -> El {
    // IPv4 is what people recognise; show IPv6 only when there's nothing else.
    let v4: Vec<String> = me.addresses.iter().filter(|a| a.is_ipv4()).map(IpAddr::to_string).collect();
    let addresses = if v4.is_empty() {
        me.addresses.iter().map(IpAddr::to_string).collect::<Vec<_>>().join(", ")
    } else {
        v4.join(", ")
    };
    section(
        "me",
        "This computer",
        t,
        vec![
            field("name", "Name", me.name.clone(), t),
            field("id", "ID", me.id.short(), t),
            field("addresses", "Addresses", addresses, t),
            field("port", "Port", me.port.to_string(), t),
        ],
        "",
    )
}

fn section(key: &'static str, title: &'static str, t: tok::Theme, rows: Vec<El>, empty: &'static str) -> El {
    let mut card = col()
        .key(format!("{key}/card"))
        .w_full()
        .px(space::S3)
        .py(space::S3)
        .gap(space::S3)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border);
    if rows.is_empty() {
        card = card
            .child(text(empty).key(format!("{key}/empty")).w_full().wrap().font(type_::BODY).color(t.text_secondary));
    }
    for r in rows {
        card = card.child(r);
    }
    col().key(key).w_full().gap(space::S2).child(text(title).font(type_::SECTION).color(t.text_secondary)).child(card)
}

fn computer_row(c: &Computer, t: tok::Theme, detail: El, action: El) -> El {
    row()
        .key(format!("computer/{}", c.id.to_hex()))
        .w_full()
        .gap(space::S3)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .gap(space::S1)
                .child(text(c.name.clone()).font(type_::LABEL).color(t.text).truncate())
                .child(detail),
        )
        .child(action)
}

fn field(key: &'static str, label: &'static str, value: String, t: tok::Theme) -> El {
    row()
        .key(format!("field/{key}"))
        .w_full()
        .gap(space::S3)
        .child(text(label).font(type_::LABEL).color(t.text).grow(1.0))
        .child(text(value).font(type_::BODY).color(t.text_secondary).selectable(true))
}

fn button(
    key: &str,
    label: &str,
    primary: bool,
    t: tok::Theme,
    dark: bool,
    on_press: impl Fn(&mut Ui, &mut Tx) + 'static,
) -> El {
    let (fill, ink) = if primary { (tok::accent(0, dark), Color::WHITE) } else { (t.card, t.text) };
    let mut b = row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .h(28.0)
        .px(space::S3)
        .center()
        .radius(radius::MD)
        .fill(fill)
        .on_press_tx(on_press)
        .child(text(label.to_owned()).font(type_::LABEL).color(ink));
    if !primary {
        b = b.border(1.0, t.card_border);
    }
    b
}

/// Ctrl/Cmd+W closes the window (Otherdesk stays in the tray), Ctrl/Cmd+Q quits.
fn on_key(_: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Command('w') => tx.close_window(),
        Key::Command('q') => tx.quit(),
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
        scenes: &[("empty", scene_empty), ("computers", scene_computers), ("pairing", scene_pairing)],
        ..AppSpec::new("Otherdesk", (520.0, 720.0), Ui::new, view)
    })
    // Our own titlebar in place of Windows': the view draws it, Rune adds the
    // caption buttons and keeps snap layouts, resizing and the window menu.
    .titlebar(Titlebar::new(TITLEBAR_HEIGHT))
    .keep_running();

    // The tray must outlive `app.run()`: dropping it removes the icon.
    let tray: Arc<Mutex<Option<Tray>>> = Arc::new(Mutex::new(None));
    // Started after the first frame so the window shows at once. Rune skips
    // `on_ready` in headless runs, so those touch neither the network nor the tray.
    let handle = app.handle();
    let slot = tray.clone();
    let app = app.on_ready(move |_| {
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        match make_tray(handle.clone()) {
            Ok(t) => *slot = Some(t),
            Err(err) => eprintln!("otherdesk: no tray icon: {err}"),
        }
        start_node(handle.clone());
    });

    app.run();
    drop(tray.lock().unwrap_or_else(|e| e.into_inner()).take());
}

fn start_node(handle: AppHandle<Ui>) {
    let events = handle.clone();
    let notify = move |event: Event| {
        if let Event::PairingRequested { .. } = event {
            events.open();
        }
        events.update(|s: &mut Ui, _| s.refresh());
    };
    match Node::start(NodeConfig::default(), notify) {
        Ok(node) => handle.update(move |s: &mut Ui, _| {
            s.node = Some(node);
            s.refresh();
        }),
        Err(e) => {
            let message = format!("Otherdesk couldn't start: {e}");
            handle.update(move |s: &mut Ui, _| s.error = Some(message));
        }
    }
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
    }
}

fn sample(name: &str, byte: u8, ip: &str, status: Status) -> Computer {
    Computer {
        id: DeviceId([byte; 32]),
        name: name.into(),
        addresses: if ip.is_empty() { vec![] } else { vec![format!("{ip}:47480").parse().unwrap()] },
        status,
        drive: None,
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
        me: sample_me(),
        computers: vec![
            Computer {
                drive: Some(DriveState::Ready("Z:".into())),
                ..sample("LAPTOP", 0x51, "192.168.100.31", Status::Connected)
            },
            sample("MEDIA-PC", 0x62, "", Status::Paired),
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

fn scene_pairing(s: &mut Ui) {
    scene_computers(s);
    if let Some(net) = &mut s.net {
        net.computers[2].status =
            Status::Pairing { code: PairingCode(482_913), confirmed_here: false, confirmed_there: true };
    }
}
