//! The five pages. Each gives the line under its name, if any, and its
//! sections from top to bottom.

use std::net::IpAddr;

use otherdesk_core::{
    Acceleration, Adaptive, Chroma, Computer, DeviceId, DriveState, Engine, FrameRate, InternetStatus, Link,
    N0_SERVERS, OwnMonitors, PROTOCOL_VERSION, Problem, Quality, RemoteUpdate, Settings, Snapshot, Status,
    StreamProfile, StreamQuality, StreamSettings, Streaming, UpdateReply, VideoCodec, Wake, megabits, millis,
};
use otherdesk_update::{Download, is_newer};
use rune::{Align, Color, El, Tx, col, el, icon, row, text, text_input};

use crate::icons;
use crate::paused::Shared;
use crate::shell::Page as Tab;
use crate::theme::{Palette, ty};
use crate::widgets::{
    Act, Kind, Presence, act, button, button_with, caption, choice_row, computer_tile, group, heading, item, live_line,
    paused_row, presence, section, segmented, signal_meter, switch_row, title,
};
use crate::{Confirm, Service, Ui, diagnostics, find, log, sentence};

type Page = (Option<String>, Vec<El>);

fn note(p: &Palette, key: &str, words: &str) -> El {
    item(key, None, caption(p, words), None, None)
}

// Overview

pub fn overview(s: &Ui, p: &Palette, net: &Snapshot) -> Page {
    let mut sections = Vec::new();
    let paired: Vec<&Computer> = net.computers.iter().filter(|c| c.status.is_paired()).collect();

    if !net.desktops.is_empty() {
        sections.push(section(
            "desktops",
            Some(heading(p, "desktops", "Desktops", Some("Switch between them with Ctrl+Win+← and →."))),
            desktop_strip(p, net, &paired),
        ));
    }

    let mut rows: Vec<El> = paired.iter().map(|c| paired_row(s, p, net, c)).collect();
    // A paired computer that isn't here may be on another network: say why
    // it isn't reached there, when that is something to set here.
    if paired.iter().any(|c| c.status != Status::Connected && c.addresses.is_empty())
        && let Some(why) = internet_trouble(&net.me.internet)
    {
        rows.push(item(
            "internet",
            Some(el().size(32.0, 32.0).center().child(icon(&icons::WIFI, 18.0).color(p.text3)).a11y_hidden()),
            caption(p, why),
            None,
            Some(button(
                p,
                "internet/open",
                if net.me.internet == InternetStatus::Off { "Turn on…" } else { "See why" },
                Kind::Secondary,
                act(|s, _| s.go(Tab::ThisComputer)),
            )),
        ));
    }
    sections.push(section(
        "paired",
        Some(heading(p, "paired", "Paired computers", None)),
        if rows.is_empty() {
            group(p, "paired", vec![note(p, "none", "None yet. Pair with a computer on this network below.")])
        } else {
            group(p, "paired", rows)
        },
    ));

    let mut nearby: Vec<El> = net
        .computers
        .iter()
        .filter(|c| matches!(c.status, Status::Found | Status::Connecting) || s.pairing.is_quiet(c.id))
        .map(|c| nearby_row(p, c))
        .collect();
    let none = nearby.is_empty();
    if none {
        nearby.push(find::searching(p, s.find.looked_long));
    }
    // Nothing at all to work with yet: say what may be in the way. Else it's
    // there for whoever misses one.
    if s.find.looked_long {
        if none && paired.is_empty() {
            nearby.extend([find::causes(p), find::by_address(s, p, net)]);
        } else {
            nearby.push(find_help(s, p));
            if s.find.open {
                nearby.extend([find::causes(p), find::by_address(s, p, net)]);
            }
        }
    }
    sections.push(section("nearby", Some(heading(p, "nearby", "On this network", None)), group(p, "nearby", nearby)));

    (Some("Turn a virtual desktop into another computer.".into()), sections)
}

fn find_help(s: &Ui, p: &Palette) -> El {
    let open = s.find.open;
    item(
        "find",
        None,
        caption(p, "Not seeing a computer you expect?"),
        None,
        Some(
            button(
                p,
                "find/help",
                if open { "Hide" } else { "What to check" },
                Kind::Quiet,
                act(move |s, _| s.find.open = !open),
            )
            .expanded(open),
        ),
    )
}

fn paired_row(s: &Ui, p: &Palette, net: &Snapshot, c: &Computer) -> El {
    let id = c.id;
    let key = id.to_hex();
    let (state, words) = match c.status {
        Status::Connected => (Presence::Here, "Connected"),
        _ if c.addresses.is_empty() => (Presence::Away, "Not on the network"),
        _ => (Presence::Away, "Not connected"),
    };
    let mut line =
        row().gap(7.0).center_y().child(presence(p, state)).child(text(words).font(ty::CAPTION).color(p.text2));
    let after = match (c.status, c.link, c.wake) {
        (Status::Connected, Some(link), _) => Some((link_words(link), p.text3)),
        (Status::Connected, None, _) => None,
        (_, _, Wake::Away) => Some(("Wakes up only from its own network", p.text3)),
        (_, _, Wake::Waking) => Some(("Waking up…", p.text2)),
        (_, _, Wake::NoAnswer) => Some(("Didn't wake up", p.amber)),
        _ => None,
    };
    if let Some((words, color)) = after {
        line = line.child(text("·").font(ty::CAPTION).color(p.text3)).child(text(words).font(ty::CAPTION).color(color));
    }
    // How good the connection is, in a word: the numbers are on Screen &
    // streaming.
    if c.status == Status::Connected
        && let Some(quality) = c.quality()
    {
        line = line
            .child(text("·").font(ty::CAPTION).color(p.text3))
            .child(signal_meter(p, quality.bars()))
            .child(text(quality.word()).font(ty::CAPTION).color(p.text3).label(quality_words(quality)));
    }
    if net.watched_by.contains(&c.name) {
        line = line
            .child(text("·").font(ty::CAPTION).color(p.text3))
            .child(icon(&icons::EYE, 13.0).color(p.amber).a11y_hidden())
            .child(text("Sees this screen").font(ty::CAPTION).color(p.amber));
    }
    // Its version, when that matters, on a line of its own: what it says can be long.
    let versions = versions(c);
    let mut more = Vec::new();
    more.extend(versions.line(p));
    // The internet is on here, and this computer never said how to reach it
    // there: it is looked for at their meeting point, where it waits once
    // it runs an Otherdesk that has them, with the internet on.
    if c.status != Status::Connected && !c.internet && !matches!(net.me.internet, InternetStatus::Off) {
        more.push((
            "Looking for it over the internet: it needs this version too, with the internet on".to_owned(),
            p.text3,
        ));
    }
    // Off or away is usual, and its line says so already; what its version
    // means is said above.
    if let Some(problem @ (Problem::NotSaved(_) | Problem::DifferentComputer | Problem::Failed(_))) = &c.problem {
        more.push((sentence(&problem.to_string()), p.amber));
    }
    let line = if more.is_empty() {
        line
    } else {
        let mut lines = col().w_full().gap(2.0).child(line);
        for (words, color) in more {
            lines = lines.child(text(words).w_full().wrap().font(ty::CAPTION).color(color));
        }
        lines
    };

    let mut actions = row().gap(4.0).center_y();
    if c.status != Status::Connected && matches!(c.wake, Wake::Ready | Wake::NoAnswer) {
        actions = actions.child(button(
            p,
            &format!("wake/{key}"),
            "Wake up",
            Kind::Secondary,
            act(move |s, _| s.with_node_apart(move |n| n.wake(id))),
        ));
    }
    match versions.offer {
        Offer::Nothing => {}
        Offer::UpdateIt(kind) => {
            actions = actions.child(button(
                p,
                &format!("update/{key}"),
                "Update it",
                kind,
                act(move |s, tx| ask_first(s, tx, Confirm::Update(id))),
            ));
        }
        Offer::UpdateThisOne => {
            actions = actions.child(button(
                p,
                &format!("update-here/{key}"),
                "Update this one",
                Kind::Primary,
                act(|s, _| {
                    s.go(Tab::ThisComputer);
                    if let Some(updates) = &s.updates {
                        updates.check_now();
                    }
                }),
            ));
        }
    }
    if let Some(DriveState::Ready(path)) = &c.drive {
        actions = actions.child(button_with(
            p,
            &format!("drive/open/{key}"),
            if is_letter(path) { format!("Open {path}") } else { "Open files".to_owned() }.as_str(),
            Some(&icons::FOLDER_OPEN),
            Kind::Secondary,
            act(move |s, _| s.with_node_apart(move |n| n.show_drive(id))),
        ));
    }
    actions = actions.child(button(
        p,
        &format!("unpair/{key}"),
        "Unpair",
        Kind::Quiet,
        act(move |s, tx| ask_first(s, tx, Confirm::Unpair(id))),
    ));

    let row = item(
        &format!("computer/{key}"),
        Some(computer_tile(p, c.status == Status::Connected)),
        text(c.name.clone()).font(ty::STRONG).color(p.text).truncate(),
        Some(line),
        Some(actions),
    );
    match s.confirm {
        Some(confirm @ (Confirm::Unpair(asked) | Confirm::Update(asked))) if asked == id => {
            col().key(format!("computer/{key}/asks")).w_full().child(row).child(confirm_strip(p, c, confirm))
        }
        _ => row,
    }
}

/// Asks under the computer's row whether to do `what`. Focus goes to the
/// answer that changes nothing.
fn ask_first(s: &mut Ui, tx: &mut Tx, what: Confirm) {
    s.error = None;
    s.confirm = Some(what);
    tx.focus_when_shown("confirm/cancel", true);
}

fn confirm_strip(p: &Palette, c: &Computer, what: Confirm) -> El {
    let (id, key, name) = (c.id, c.id.to_hex(), &c.name);
    let (words, yes, trigger) = match what {
        Confirm::Unpair(_) if c.status == Status::Connected => (
            format!(
                "Unpair {name}? Both computers forget each other. To connect them again, you pair them with a new code."
            ),
            "Unpair",
            format!("unpair/{key}"),
        ),
        Confirm::Unpair(_) => (
            format!(
                "Unpair {name}? This computer forgets it now, and {name} finds out the next time it tries to connect. To connect them again, you pair them with a new code."
            ),
            "Unpair",
            format!("unpair/{key}"),
        ),
        Confirm::Update(_) => (
            format!(
                "Update Otherdesk on {name}? It can close there for a minute or two, ending what is open between the two computers. Windows may ask whoever is there to allow it."
            ),
            "Update it",
            format!("update/{key}"),
        ),
    };
    let back = trigger.clone();
    col()
        .key("confirm")
        .role("alertdialog")
        .label(words.clone())
        .w_full()
        .pl(60.0)
        .pr(16.0)
        .pb(14.0)
        .gap(10.0)
        .on_escape(move |s: &mut Ui, tx| {
            s.confirm = None;
            tx.focus(back.clone(), true);
        })
        .child(text(words).w_full().wrap().font(ty::BODY).color(p.text))
        .child(
            row()
                .gap(8.0)
                .child(button(
                    p,
                    "confirm/yes",
                    yes,
                    Kind::Primary,
                    act(move |s, _| {
                        s.confirm = None;
                        match what {
                            Confirm::Unpair(_) => s.with_node_apart(move |n| n.unpair(id)),
                            Confirm::Update(_) => s.update_remote(id),
                        }
                    }),
                ))
                .child(button(
                    p,
                    "confirm/cancel",
                    "Cancel",
                    Kind::Secondary,
                    act(move |s, tx| {
                        s.confirm = None;
                        tx.focus(trigger.clone(), false);
                    }),
                )),
        )
}

/// What a paired computer's Otherdesk is to this one's, and what to do.
struct Versions {
    /// What to say, if anything.
    words: Option<String>,
    /// Whether that is a problem, or only news.
    warn: bool,
    offer: Offer,
}

enum Offer {
    Nothing,
    /// Ask it to update, with a button of this kind.
    UpdateIt(Kind),
    /// It is the newer one: update this computer.
    UpdateThisOne,
}

impl Versions {
    fn line(&self, p: &Palette) -> Option<(String, Color)> {
        self.words.clone().map(|w| (w, if self.warn { p.amber } else { p.text3 }))
    }
}

/// Compares `c`'s Otherdesk with this one: computers on different
/// versions of how Otherdesk talks can't connect, but one can always be
/// asked to update to the newest.
fn versions(c: &Computer) -> Versions {
    let ours = otherdesk_core::VERSION;
    let Some(version) = &c.version else {
        return Versions { words: None, warn: false, offer: Offer::Nothing };
    };
    let theirs = version.app.as_deref();
    let named = |v: Option<&str>| v.map_or_else(|| "Otherdesk".to_owned(), |v| format!("Otherdesk {v}"));
    let newer = theirs.map_or(version.protocol > PROTOCOL_VERSION, |v| is_newer(v, ours));
    let older = theirs.map_or(version.protocol < PROTOCOL_VERSION, |v| is_newer(ours, v));
    let incompatible = !version.compatible();
    match &c.update {
        RemoteUpdate::Asking => {
            return Versions { words: Some("Asking it to update…".into()), warn: false, offer: Offer::Nothing };
        }
        RemoteUpdate::Answered(UpdateReply::Started { to, .. }) => {
            return Versions {
                words: Some(format!("Updating to Otherdesk {to}…")),
                warn: false,
                offer: Offer::Nothing,
            };
        }
        RemoteUpdate::Answered(UpdateReply::Refused(why)) => {
            return Versions {
                words: Some(format!("Couldn't update: {why}")),
                warn: true,
                offer: Offer::UpdateIt(Kind::Secondary),
            };
        }
        RemoteUpdate::Failed(why) => {
            return Versions {
                words: Some(format!("Couldn't ask it to update: {why}")),
                warn: true,
                offer: Offer::UpdateIt(Kind::Secondary),
            };
        }
        RemoteUpdate::Answered(UpdateReply::UpToDate { version }) if !newer => {
            // It has the newest there is, and so, by now, does this one.
            let words = if incompatible {
                format!("Has the newest Otherdesk, {version}: update this one to connect")
            } else {
                format!("Has the newest Otherdesk, {version}")
            };
            let behind = incompatible || is_newer(version, ours);
            let offer = if behind { Offer::UpdateThisOne } else { Offer::Nothing };
            return Versions { words: Some(words), warn: incompatible, offer };
        }
        RemoteUpdate::Answered(UpdateReply::UpToDate { .. }) | RemoteUpdate::Idle => {}
    }
    if newer {
        let words = if incompatible {
            format!("Runs {}. Update this computer so both run the same version.", named(theirs))
        } else {
            format!("Runs {}, newer than this one", named(theirs))
        };
        Versions { words: Some(words), warn: incompatible, offer: Offer::UpdateThisOne }
    } else if incompatible {
        let words =
            format!("Runs {}. To connect, update Otherdesk to the same version on both computers.", named(theirs));
        Versions { words: Some(words), warn: true, offer: Offer::UpdateIt(Kind::Primary) }
    } else if older {
        Versions {
            words: Some(format!("Runs {}", named(theirs))),
            warn: false,
            offer: Offer::UpdateIt(Kind::Secondary),
        }
    } else {
        Versions { words: None, warn: false, offer: Offer::Nothing }
    }
}

fn nearby_row(p: &Palette, c: &Computer) -> El {
    let id = c.id;
    let key = id.to_hex();
    let words = |words: String, color: Color| text(words).w_full().wrap().font(ty::CAPTION).color(color);
    let (line, action) = match (c.status, &c.problem) {
        (Status::Connecting, _) => (
            row()
                .gap(7.0)
                .center_y()
                .child(presence(p, Presence::Reaching))
                .child(text("Connecting…").font(ty::CAPTION).color(p.text2)),
            Some(button(
                p,
                &format!("pair/cancel/{key}"),
                "Cancel",
                Kind::Quiet,
                act(move |s, _| s.decline_pairing(id)),
            )),
        ),
        // Declined a moment ago: it doesn't take the window over.
        (Status::Pairing { .. }, _) => (
            words("Wants to pair again. You declined it a moment ago.".into(), p.text2),
            Some(
                row()
                    .gap(4.0)
                    .child(button(
                        p,
                        &format!("pair/show/{key}"),
                        "Show code",
                        Kind::Secondary,
                        act(move |s, _| s.pairing.show(id)),
                    ))
                    .child(button(
                        p,
                        &format!("pair/decline/{key}"),
                        "Decline",
                        Kind::Quiet,
                        act(move |s, _| s.decline_pairing(id)),
                    )),
            ),
        ),
        // Pressing Pair can't help until one of the two is updated.
        (_, Some(problem @ Problem::Incompatible { .. })) => (words(sentence(&problem.to_string()), p.amber), None),
        (_, problem) => {
            let addr = c.addresses.first().map(|a| a.ip().to_string()).unwrap_or_default();
            let line = match problem {
                Some(problem) => words(format!("Couldn't pair: {problem}."), p.amber),
                None => words(addr, p.text2),
            };
            let label = if problem.is_some() { "Try again" } else { "Pair" };
            let pair = act(move |s, _| {
                s.pairing.want(id, std::time::Instant::now());
                s.with_node_apart(move |n| n.pair(id));
            });
            (line, Some(button(p, &format!("pair/{key}"), label, Kind::Primary, pair)))
        }
    };
    item(
        &format!("computer/{key}"),
        Some(computer_tile(p, false)),
        text(c.name.clone()).font(ty::STRONG).color(p.text).truncate(),
        Some(line),
        action,
    )
}

/// Gives `computer` a desktop, one however often it's asked for.
fn make_desktop(s: &mut Ui, computer: DeviceId) {
    s.with_node(move |n| {
        if n.snapshot().desktops.iter().any(|d| d.computer == Some(computer)) {
            return Ok(());
        }
        n.make_desktop(computer).map(|_| ())
    });
}

/// This computer's virtual desktops as small screens, side by side. One that
/// shows another computer wears its colour; the one you're on is ringed. A
/// paired computer with no desktop yet gets an empty outline to make one.
fn desktop_strip(p: &Palette, net: &Snapshot, paired: &[&Computer]) -> El {
    let (w, h) = (148.0, 92.0);
    let mut strip = row().key("strip").role("list").label("Desktops").w_full().gap(16.0).wrap();
    for d in &net.desktops {
        let shows = d.computer.and_then(|id| net.computers.iter().find(|c| c.id == id));
        let mut screen = col().key("screen").size(w, h).radius(9.0).continuous_corners().center().gap(4.0);
        screen = match shows {
            Some(c) => {
                let live = c.status == Status::Connected;
                screen
                    .gradient(
                        p.peer.alpha(if live { 0.26 } else { 0.14 }),
                        p.peer.alpha(if live { 0.12 } else { 0.06 }),
                    )
                    .border(1.0, p.peer.alpha(if live { 0.45 } else { 0.25 }))
                    .child(icon(&icons::LINK, 16.0).color(p.peer_text).a11y_hidden())
                    .child(text(c.name.clone()).font(ty::STRONG).color(p.peer_text).truncate())
            }
            None => screen.fill(p.desk).border(1.0, p.desk_border),
        };
        // A taskbar along the bottom edge, so the shape reads as a screen.
        screen = screen.child(
            el().key("taskbar")
                .pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(8.0)
                .corners([0.0, 0.0, 9.0, 9.0])
                .fill(if shows.is_some() { p.peer.alpha(0.12) } else { p.hair })
                .a11y_hidden(),
        );
        if d.current {
            screen = screen.outline(2.0, 2.0, p.accent);
        }
        let label = match (shows, d.current) {
            (_, true) => format!("{} · You're here", d.name),
            (Some(_), false) => d.name.clone(),
            (None, false) => d.name.clone(),
        };
        strip = strip.child(
            col()
                .key(format!("desktop/{}", d.id.0))
                .role("listitem")
                .label(match shows {
                    Some(c) => format!("{}, shows {}", d.name, c.name),
                    None => d.name.clone(),
                })
                .w(w)
                .gap(8.0)
                .child(screen)
                .child(text(label).font(ty::CAPTION).color(if d.current { p.text } else { p.text2 }).truncate()),
        );
    }
    if net.can_make_desktops {
        for c in paired.iter().filter(|c| !net.desktops.iter().any(|d| d.computer == Some(c.id))) {
            let computer = c.id;
            strip = strip.child(
                col()
                    .key(format!("desktop/make/{}", computer.to_hex()))
                    .role("button")
                    .label(format!("Give {} a desktop", c.name))
                    .focusable(true)
                    .w(w)
                    .gap(8.0)
                    .on_press_tx(move |s: &mut Ui, _| make_desktop(s, computer))
                    .child(
                        el().key("screen")
                            .size(w, h)
                            .radius(9.0)
                            .continuous_corners()
                            .border(1.0, p.text3.alpha(0.7))
                            .border_dash(4.0, 3.0)
                            .hover(p.hover)
                            .press(p.press)
                            .center()
                            .child(icon(&icons::PLUS, 18.0).color(p.text2).a11y_hidden()),
                    )
                    .child(text(format!("Give {} a desktop", c.name)).font(ty::CAPTION).color(p.text2).truncate()),
            );
        }
    }
    strip
}

/// `row`, or while sharing is paused what it goes back to.
fn paused_or(s: &Ui, p: &Palette, key: &str, label: &str, was_on: fn(&Shared) -> bool, row: impl FnOnce() -> El) -> El {
    match s.paused() {
        Some(was) => paused_row(p, key, label, was_on(was)),
        None => row(),
    }
}

// Screen & streaming

pub fn screen(s: &Ui, p: &Palette, net: &Snapshot) -> Page {
    let mut sections = Vec::new();
    let shared = net.settings.share_screen;
    let label = "Let paired computers see this screen";
    let mut rows = vec![paused_or(
        s,
        p,
        "screen/share",
        label,
        |was| was.screen,
        || {
            switch_row(
                p,
                "screen/share",
                label,
                None,
                shared,
                act(move |s, _| {
                    s.with_node(move |n| n.set_settings(Settings { share_screen: !shared, ..n.settings() }))
                }),
            )
        },
    )];
    if shared {
        let sound = net.settings.share_sound;
        rows.push(switch_row(
            p,
            "screen/sound",
            "Let them hear this computer's sound",
            Some(caption(p, "What plays on its speakers, while they see its screen.")),
            sound,
            act(move |s, _| s.with_node(move |n| n.set_settings(Settings { share_sound: !sound, ..n.settings() }))),
        ));
    }
    if !net.watched_by.is_empty() {
        rows.push(live_line(p, "screen/watched", &icons::EYE, format!("Seen now by {}", net.watched_by.join(", "))));
    }
    if let Some(service) = s.service {
        rows.push(service_row(p, service));
    }
    sections.push(section("share", None, group(p, "share", rows)));
    sections.push(stream_section(s, p, &net.settings.stream));
    sections.push(desktops_section(p, net));
    if let Some(connections) = connections_section(s, p, net) {
        sections.push(connections);
    }
    (None, sections)
}

fn quality_words(quality: Quality) -> String {
    format!("{} connection", quality.word())
}

/// How good the connection to each connected computer is, with the
/// numbers: how long it takes there and back and, while its screen shows
/// here, what that stream carries.
fn connections_section(ui: &Ui, p: &Palette, net: &Snapshot) -> Option<El> {
    // The screen service can stream even when nobody is signed in to run the main session.
    let connected: Vec<&Computer> =
        net.computers.iter().filter(|c| c.status == Status::Connected || c.streaming.is_some()).collect();
    if connected.is_empty() {
        return None;
    }
    let heavy = net.settings.stream.adaptive == Adaptive::Off
        && matches!(net.settings.stream.quality, StreamQuality::Max | StreamQuality::Lossless);
    let rows = connected
        .iter()
        .map(|c| {
            let key = c.id.to_hex();
            let mut lines = col().w_full().gap(2.0);
            let first = match c.latency {
                Some(l) => {
                    let mut words = format!("{} · {} there and back", l.quality().word(), millis(l.round_trip));
                    if l.jitter >= std::time::Duration::from_millis(1) {
                        words.push_str(&format!(", varies by {}", millis(l.jitter)));
                    }
                    if let Some(link) = c.link {
                        words.push_str(&format!(" · {}", link_words(link)));
                    }
                    words
                }
                None if c.status != Status::Connected => "Screen stream only".to_owned(),
                None => "Measuring…".to_owned(),
            };
            lines = lines.child(caption(p, first));
            let mut trailing = row().gap(12.0).center_y();
            if let Some(q) = c.quality() {
                trailing = trailing.child(signal_meter(p, q.bars()));
            }
            let id = c.id;
            let open = ui.diagnostics == Some(id);
            if let Some(s) = &c.streaming {
                let size = s.picture.map(|(w, h, _)| format!("{w}×{h} · ")).unwrap_or_default();
                lines = lines.child(caption(
                    p,
                    format!("{size}{:.0} fps shown · {}", s.pictures_per_second, megabits(s.bits_per_second)),
                ));
                if let Some(why) = s.fallback {
                    lines = lines.child(caption(p, format!("Fallback: {why}")));
                }
                trailing = trailing.child(
                    button(
                        p,
                        "details",
                        if open { "Hide details" } else { "Details" },
                        Kind::Secondary,
                        act(move |s, _| s.diagnostics = (!open).then_some(id)),
                    )
                    .label(format!("Stream details for {}", c.name))
                    .expanded(open),
                );
            }
            if heavy && c.quality().is_some_and(|q| q >= Quality::Fair) {
                lines = lines.child(
                    text("Balanced or Data saver in Advanced may keep up better on this connection.")
                        .font(ty::CAPTION)
                        .color(p.text3)
                        .w_full()
                        .wrap(),
                );
            }
            let summary =
                item("summary", Some(computer_tile(p, true)), title(p, c.name.clone()), Some(lines), Some(trailing));
            let mut connection = col().key(format!("connection/{key}")).w_full().child(summary);
            if open && let Some(stream) = &c.streaming {
                let mut details = col().key("metrics").w_full().px(16.0).pb(14.0).gap(6.0);
                for (label, value) in stream_details(stream) {
                    details = details.child(
                        row()
                            .key(label)
                            .w_full()
                            .gap(8.0)
                            .child(text(label).w(116.0).font(ty::CAPTION).color(p.text))
                            .child(text(value).grow(1.0).min_w(0.0).wrap().font(ty::CAPTION).color(p.text2)),
                    );
                }
                connection = connection.child(details);
            }
            connection
        })
        .collect();
    let about = "While a screen is streaming, open Details to see what both computers are using.";
    Some(section(
        "connections",
        Some(heading(p, "connections", "Connections", Some(about))),
        group(p, "connections", rows),
    ))
}

fn codec_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "H.264",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::Av1 => "AV1",
        VideoCodec::Lossless => "lossless",
    }
}

fn engine_name(engine: Engine) -> &'static str {
    match engine {
        Engine::Hardware => "hardware",
        Engine::Software => "software",
        Engine::Mixed => "mixed",
        Engine::Unknown => "unknown",
    }
}

/// Only observations, never preferences: a fallback can change the active format.
fn stream_details(s: &Streaming) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    let codec = s.format.map(|f| f.codec).or_else(|| s.picture.map(|(_, _, c)| c));
    if codec == Some(VideoCodec::Lossless) {
        rows.push(("Format", "Lossless · no video streams".into()));
    } else {
        if let Some(codec) = codec {
            let mut format = codec_name(codec).to_owned();
            if let Some(f) = s.format {
                format.push_str(if f.full_chroma { " · 4:4:4 · 2 streams" } else { " · 4:2:0 · 1 stream" });
            }
            rows.push(("Format", format));
        }
        rows.push((
            "Acceleration",
            format!("Host encoder: {} · local decoder: {}", engine_name(s.encoder), engine_name(s.decoder)),
        ));
    }
    let mut rate = format!("{:.1} fps shown", s.pictures_per_second);
    if let Some(target) = s.target_fps {
        rate.push_str(&format!(" · {target} fps target"));
    }
    if let Some(why) = s.limited_by {
        rate.push_str(&format!(" · limited by {why}"));
    }
    rows.push(("Frame rate", rate));
    let mut counts = format!("{} received · {} decoded · {} skipped locally", s.received, s.decoded, s.skipped);
    if let Some(n) = s.in_flight {
        counts.push_str(&format!(" · {n} in flight"));
    }
    rows.push(("Pictures", counts));
    if let Some(latency) = s.latency {
        rows.push((
            "Stream round trip",
            format!("{} including queued data · {} jitter", millis(latency.round_trip), millis(latency.jitter)),
        ));
    }
    let mut timing = |label, samples: &[(&str, Option<std::time::Duration>)]| {
        let parts: Vec<_> =
            samples.iter().filter_map(|(name, time)| time.map(|t| format!("{name} {}", millis(t)))).collect();
        if !parts.is_empty() {
            rows.push((label, parts.join(" · ")));
        }
    };
    timing(
        "Host p95",
        &[("Capture", s.capture_p95), ("conversion", s.conversion_p95), ("encode", s.encode_p95), ("send", s.send_p95)],
    );
    timing(
        "Local decode p95",
        &[("Queue", s.queue_p95), ("decode", s.decode_p95), ("conversion", s.decode_conversion_p95)],
    );
    timing(
        "Local display p95",
        &[("Queue", s.present_queue_p95), ("Present call", s.present_p95), ("receipt to Present", s.display_p95)],
    );
    timing(
        "Frame intervals",
        &[("Host p95", s.source_interval_p95), ("local p95", s.interval_p95), ("local p99", s.interval_p99)],
    );
    timing("Input", &[("Local wait max", s.input_wait_max), ("host injection p95", s.input_p95)]);
    rows
}

/// The service that lets paired computers see and use this computer
/// locked, on the sign-in screen and on UAC prompts.
fn service_row(p: &Palette, service: Service) -> El {
    let (detail, buttons): (&str, &[(&str, bool, Kind)]) = match service {
        Service::Missing => (
            "Let paired computers see and use this computer when it's locked, on the sign-in screen and on administrator prompts too. Windows asks once to allow it.",
            &[("Install", true, Kind::Secondary)],
        ),
        Service::Running => (
            "Paired computers can unlock this computer, press Ctrl+Alt+Del and answer its administrator prompts. It starts with Windows.",
            &[("Update", true, Kind::Quiet), ("Remove", false, Kind::Quiet)],
        ),
        Service::Stopped => {
            ("Installed, but not running.", &[("Start", true, Kind::Secondary), ("Remove", false, Kind::Quiet)])
        }
        Service::Busy => ("Waiting for Windows…", &[]),
    };
    let mut actions = row().gap(4.0).center_y();
    for &(label, install, kind) in buttons {
        actions = actions.child(button(
            p,
            &format!("service/{}", label.to_lowercase()),
            label,
            kind,
            act(move |s, _| s.set_service(install)),
        ));
    }
    item(
        "screen/service",
        None,
        title(p, "Also on the lock screen and UAC prompts"),
        Some(text(detail).w_full().wrap().font(ty::CAPTION).color(p.text2)),
        Some(actions),
    )
}

/// Which virtual desktop shows which computer.
fn desktops_section(p: &Palette, net: &Snapshot) -> El {
    let paired: Vec<&Computer> = net.computers.iter().filter(|c| c.status.is_paired()).collect();
    if net.desktops.is_empty() {
        return section(
            "desktops",
            Some(heading(p, "desktops", "Desktops", None)),
            group(p, "desktops", vec![note(p, "none", "Virtual desktops aren't available on this computer.")]),
        );
    }
    if net.can_make_desktops {
        let about = "Give a paired computer a desktop of its own, then switch to it with Ctrl+Win+→ to see its screen.";
        let rows: Vec<El> = paired
            .iter()
            .map(|c| {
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
                            button(
                                p,
                                &format!("desktop/remove/{key}"),
                                "Remove desktop",
                                Kind::Quiet,
                                act(move |s, _| {
                                    let id = id.clone();
                                    s.with_node(move |n| n.remove_desktop(&id));
                                }),
                            ),
                        )
                    }
                    None => (
                        "No desktop yet".to_owned(),
                        button(
                            p,
                            &format!("desktop/make/{key}"),
                            "Make a desktop",
                            Kind::Secondary,
                            act(move |s, _| make_desktop(s, computer)),
                        ),
                    ),
                };
                item(
                    &format!("computer/{key}"),
                    Some(computer_tile(p, c.status == Status::Connected)),
                    title(p, c.name.clone()),
                    Some(caption(p, detail)),
                    Some(action),
                )
            })
            .collect();
        let body = if rows.is_empty() {
            group(p, "desktops", vec![note(p, "none", "Pair with a computer to give it a desktop here.")])
        } else {
            group(p, "desktops", rows)
        };
        return section("desktops", Some(heading(p, "desktops", "Desktops", Some(about))), body);
    }

    // This Windows doesn't let us make desktops: people make them and pick
    // which computer each shows.
    let about = "Pick a desktop to show another computer's screen. Make a new desktop with Ctrl+Win+D and name it in Task View (Win+Tab).";
    let rows: Vec<El> = net
        .desktops
        .iter()
        .map(|d| {
            let mut options: Vec<(String, bool, Act)> = Vec::new();
            let id = d.id.clone();
            options.push(("Normal".into(), d.computer.is_none(), {
                let id = id.clone();
                act(move |s, _| {
                    let id = id.clone();
                    s.with_node(move |n| n.set_desktop(&id, None));
                })
            }));
            for c in &paired {
                let (id, computer) = (id.clone(), c.id);
                options.push((
                    c.name.clone(),
                    d.computer == Some(computer),
                    act(move |s, _| {
                        let id = id.clone();
                        s.with_node(move |n| n.set_desktop(&id, Some(computer)));
                    }),
                ));
            }
            let name = if d.current { format!("{} · You're here", d.name) } else { d.name.clone() };
            choice_row(p, &format!("desktop/{}", d.id.0), &name, segmented(p, "shows", &name, 112.0, options), None)
        })
        .collect();
    section("desktops", Some(heading(p, "desktops", "Desktops", Some(about))), group(p, "desktops", rows))
}

// Read the latest settings when pressed: sound and stats can also change in the viewer.
fn change_stream(change: impl Fn(&mut StreamSettings) + Clone + Send + 'static) -> Act {
    act(move |s, _| {
        let change = change.clone();
        s.with_node(move |n| {
            let mut now = n.settings();
            change(&mut now.stream);
            n.set_settings(now)
        })
    })
}

fn choices<T: Copy + Eq + Send + 'static, const N: usize>(
    current: T,
    options: [(&str, T); N],
    apply: fn(&mut StreamSettings, T),
) -> Vec<(String, bool, Act)> {
    options
        .into_iter()
        .map(|(name, value)| (name.into(), current == value, change_stream(move |s| apply(s, value))))
        .collect()
}

fn profile_caption(stream: &StreamSettings) -> &'static str {
    match stream.quality {
        StreamQuality::Lossless => return "Lossless is on in Advanced. Choose a profile to switch back to video.",
        StreamQuality::Balanced => return "Balanced quality is on. Choosing a profile resets quality and delay.",
        StreamQuality::Saver => return "Data saver is on. Choosing a profile resets quality and delay.",
        StreamQuality::Max if stream.adaptive == Adaptive::Off => {
            return "Best quality is on. Choosing a profile resets quality and delay.";
        }
        StreamQuality::Max => {}
    }
    match stream.profile {
        StreamProfile::Automatic => "Adjusts to the connection to keep text clear and motion responsive.",
        StreamProfile::Productivity => "Favors sharp text and fine lines, even if motion slows down.",
        StreamProfile::Smooth => "Favors steady motion. Fine details may soften while the picture changes.",
        StreamProfile::Gaming => "Favors low video delay. Game in the viewer controls input separately.",
    }
}

fn stream_section(s: &Ui, p: &Palette, stream: &StreamSettings) -> El {
    let profiles = choices(
        stream.profile,
        [
            ("Automatic", StreamProfile::Automatic),
            ("Productivity", StreamProfile::Productivity),
            ("Smooth", StreamProfile::Smooth),
            ("Gaming", StreamProfile::Gaming),
        ],
        StreamSettings::set_profile,
    );
    let label = if stream.quality == StreamQuality::Lossless { "Saved video profile" } else { "Video profile" };
    let mut rows = vec![choice_row(
        p,
        "profile",
        label,
        segmented(p, "profile", label, 98.0, profiles),
        Some(profile_caption(stream)),
    )];
    let sound = stream.sound;
    rows.push(switch_row(
        p,
        "stream/sound",
        "Play their sound here",
        Some(caption(p, "You can also use Sound at the top of their screen.")),
        sound,
        change_stream(move |s| s.sound = !sound),
    ));
    let overlay = stream.overlay;
    rows.push(switch_row(
        p,
        "stream/overlay",
        "Keep connection stats on their screen",
        Some(caption(p, "Show delay, data rate and frame rate in a corner. You can also use Stats in the viewer.")),
        overlay,
        change_stream(move |s| s.overlay = !overlay),
    ));

    let open = s.advanced;
    rows.push(
        item(
            "advanced",
            None,
            title(p, "Advanced"),
            Some(caption(
                p,
                if stream.quality == StreamQuality::Lossless {
                    "Quality, frame rate, delay and resolution"
                } else {
                    "Quality, frame rate, colors, acceleration, codec, delay and resolution"
                },
            )),
            Some(
                icon(if open { &icons::CHEVRON_DOWN } else { &icons::CHEVRON_RIGHT }, 16.0)
                    .color(p.text2)
                    .a11y_hidden(),
            ),
        )
        .role("button")
        .label("Advanced")
        .expanded(open)
        .focusable(true)
        .hover(p.hover)
        .press(p.press)
        .on_press_tx(|s: &mut Ui, _| s.advanced = !s.advanced),
    );
    if open {
        rows.extend(advanced_stream(p, stream));
    }
    section("stream", Some(heading(p, "stream", "Streaming other screens here", None)), group(p, "stream", rows))
}

fn advanced_stream(p: &Palette, stream: &StreamSettings) -> Vec<El> {
    let mut rows = Vec::new();
    let mut add = |key: &str, label: &str, width, options, about: &str| {
        rows.push(choice_row(p, key, label, segmented(p, key, label, width, options), Some(about)));
    };
    let quality = choices(
        (stream.quality, stream.adaptive),
        [
            ("Auto", (StreamQuality::Max, Adaptive::Detail)),
            ("Motion", (StreamQuality::Max, Adaptive::Motion)),
            ("Best", (StreamQuality::Max, Adaptive::Off)),
            ("Balanced", (StreamQuality::Balanced, Adaptive::Off)),
            ("Data saver", (StreamQuality::Saver, Adaptive::Off)),
            ("Lossless", (StreamQuality::Lossless, Adaptive::Off)),
        ],
        |s, (quality, adaptive)| {
            s.quality = quality;
            s.adaptive = adaptive;
        },
    );
    let about = match stream.quality {
        StreamQuality::Max if stream.adaptive == Adaptive::Detail => "Adjusts the frame rate to keep fine detail.",
        StreamQuality::Max if stream.adaptive == Adaptive::Motion => {
            "Allows less detail during motion to reduce delay."
        }
        StreamQuality::Max => "Keeps detail high even on a busy connection. Best on a wired network.",
        StreamQuality::Balanced => "Uses less data than Best while keeping text clear.",
        StreamQuality::Saver => "Uses less data on slow connections. Text sharpens when motion stops.",
        StreamQuality::Lossless => {
            "Sends exact pixels instead of video. Needs a fast wired network. Your video preferences are saved."
        }
    };
    add("quality", "Quality", 68.0, quality, about);
    let fps = choices(
        stream.fps,
        [
            ("Auto", FrameRate::Auto),
            ("30", FrameRate::Fps30),
            ("60", FrameRate::Fps60),
            ("90", FrameRate::Fps90),
            ("120", FrameRate::Fps120),
        ],
        |s, fps| s.fps = fps,
    );
    add(
        "fps",
        "Frame rate (fps)",
        78.0,
        fps,
        "Auto adapts to the computers and the connection. A number is kept even on a still screen, so motion starts at full speed.",
    );

    if stream.quality != StreamQuality::Lossless {
        let colors = choices(
            stream.chroma,
            [("Auto", Chroma::Auto), ("4:4:4", Chroma::Full), ("4:2:0", Chroma::Subsampled)],
            |s, chroma| s.chroma = chroma,
        );
        add(
            "chroma",
            "Color detail",
            100.0,
            colors,
            "4:4:4 keeps colored text sharp when both computers can handle two streams. 4:2:0 uses one stream and less data.",
        );

        let acceleration = choices(
            stream.acceleration,
            [("Auto", Acceleration::Auto), ("Off", Acceleration::Disabled)],
            |s, acceleration| s.acceleration = acceleration,
        );
        add(
            "acceleration",
            "Hardware acceleration",
            100.0,
            acceleration,
            match stream.acceleration {
                Acceleration::Auto => "Uses hardware where available. Turn it off to troubleshoot video problems.",
                Acceleration::Disabled => "Requests software processing for troubleshooting. This can slow down video.",
            },
        );

        let codec = choices(
            stream.codec,
            [
                ("Auto", None),
                ("H.264", Some(VideoCodec::H264)),
                ("HEVC", Some(VideoCodec::Hevc)),
                ("AV1", Some(VideoCodec::Av1)),
            ],
            |s, codec| s.codec = codec,
        );
        add(
            "codec",
            "Codec",
            98.0,
            codec,
            "If unavailable, Otherdesk tries another codec. See Connections for details.",
        );
    }

    let latency = choices(stream.in_flight, [("Lowest", 1), ("Normal", 2), ("Smoothest", 3)], |s, n| s.in_flight = n);
    let about = match stream.in_flight {
        1 => "Each picture shows as soon as possible; motion may stutter if the network or decoder lags.",
        2 => "One picture can wait while the next is sent.",
        _ => "Two pictures can wait: smoothest motion, a little more delay.",
    };
    add("latency", "Delay", 100.0, latency, about);

    // Choosing the virtual display keeps what to do where there is none.
    let resolution = choices(
        (stream.virtual_display, stream.virtual_display || stream.match_resolution),
        [("Match this screen", (false, true)), ("Virtual display", (true, true)), ("Keep theirs", (false, false))],
        |s, (virtual_display, matched)| {
            s.virtual_display = virtual_display;
            if !virtual_display {
                s.match_resolution = matched;
            }
        },
    );
    let about = if stream.virtual_display {
        "The other computer shows itself at this screen's exact size and refresh rate, on an extra monitor only you see. It needs the virtual display driver, an option in its setup."
    } else if stream.match_resolution {
        "The other computer tries to match this screen's shape, then switches back when you leave."
    } else {
        "The other computer keeps its own resolution; its picture is made smaller to fit this screen if it has to."
    };
    add("resolution", "Resolution", 126.0, resolution, about);

    if stream.virtual_display {
        let own = choices(
            stream.own_monitors,
            [("Unchanged", OwnMonitors::Unchanged), ("Secondary", OwnMonitors::Secondary), ("Off", OwnMonitors::Off)],
            |s, own| s.own_monitors = own,
        );
        let about = match stream.own_monitors {
            OwnMonitors::Unchanged => {
                "They keep the taskbar and new windows; the virtual display is one more monitor. Suits using both computers at once."
            }
            OwnMonitors::Secondary => "They stay on, but the taskbar and new windows are on the virtual display.",
            OwnMonitors::Off => {
                "Everything is on the virtual display. They come back when someone uses that computer after you leave, or 10 minutes later."
            }
        };
        add("own-monitors", "Their own monitors", 100.0, own, about);
    }
    rows
}

// Clipboard

pub fn clipboard(s: &Ui, p: &Palette, net: &Snapshot) -> Page {
    if !net.me.clipboard {
        return (None, vec![group(p, "clipboard", vec![note(p, "off", "This computer's clipboard can't be shared.")])]);
    }
    let settings = &net.settings;
    let how = if settings.share_files {
        "Copy text, an image, files or folders here and paste them on any paired computer that's connected."
    } else {
        "Copy text or an image here and paste it on any paired computer that's connected."
    };
    let mut sections = Vec::new();

    if let Some(last) = &net.clipboard {
        let (mut what, refused) = match (&last.from, &last.refused) {
            (Some(from), None) => (format!("{} from {from}", last.what), false),
            (None, None) => (format!("{} sent to {}", last.what, last.to.join(", ")), false),
            (Some(from), Some(why)) => (format!("{} from {from} wasn't pasted: {why}", last.what), true),
            (None, Some(why)) => (format!("{} wasn't sent: {why}", last.what), true),
        };
        // "a 1920×1080 image from LAPTOP" starts the line, so it starts with a capital.
        if let Some(first) = what.get(..1) {
            what = first.to_uppercase() + &what[1..];
        }
        let tile = el()
            .size(32.0, 32.0)
            .radius(8.0)
            .continuous_corners()
            .fill(if refused { p.coral.alpha(0.12) } else { p.hover })
            .center()
            .a11y_hidden()
            .child(icon(&icons::CLIPBOARD, 17.0).color(if refused { p.coral } else { p.text2 }));
        sections.push(section(
            "last",
            Some(heading(p, "last", "Last copy", None)),
            group(
                p,
                "last",
                vec![item(
                    "clipboard/last",
                    Some(tile),
                    text(what).w_full().wrap().font(ty::BODY).color(p.text),
                    None,
                    None,
                )],
            ),
        ));
    }

    let files_on = settings.share_files;
    let label = "Share files and folders";
    let mut rows = vec![paused_or(
        s,
        p,
        "files",
        label,
        |was| was.copied_files,
        || {
            switch_row(
                p,
                "files",
                label,
                None,
                files_on,
                act(move |s, _| {
                    s.with_node(move |n| n.set_settings(Settings { share_files: !files_on, ..n.settings() }))
                }),
            )
        },
    )];
    if files_on {
        const LIMITS: [(&str, Option<u64>); 4] =
            [("No limit", None), ("100 MB", Some(100 << 20)), ("1 GB", Some(1 << 30)), ("10 GB", Some(10 << 30))];
        let options = LIMITS
            .iter()
            .map(|&(label, max)| -> (String, bool, Act) {
                (
                    label.to_owned(),
                    settings.max_files_bytes == max,
                    act(move |s, _| {
                        s.with_node(move |n| n.set_settings(Settings { max_files_bytes: max, ..n.settings() }))
                    }),
                )
            })
            .collect();
        rows.push(choice_row(
            p,
            "limit",
            "Largest copy of files to send or accept",
            segmented(p, "limit", "Largest copy of files", 88.0, options),
            None,
        ));
    }
    sections.push(section("files", Some(heading(p, "files", "Files and folders", None)), group(p, "files", rows)));
    (Some(how.into()), sections)
}

// Files

pub fn files(s: &Ui, p: &Palette, net: &Snapshot) -> Page {
    let mut sections = Vec::new();
    let shared = net.settings.share_drives;
    let warning = shared.then(|| {
        row().w_full().gap(6.0).child(icon(&icons::SHIELD, 13.0).color(p.text2).mt(2.0).a11y_hidden()).child(
            caption(p, "They can open, change and delete anything you can on this computer.").grow(1.0).min_w(0.0),
        )
    });
    let label = "Let paired computers open this computer's files";
    let mut rows = vec![paused_or(
        s,
        p,
        "drives/share",
        label,
        |was| was.drives,
        || {
            switch_row(
                p,
                "drives/share",
                label,
                warning,
                shared,
                act(move |s, _| {
                    s.with_node(move |n| n.set_settings(Settings { share_drives: !shared, ..n.settings() }))
                }),
            )
        },
    )];
    if !net.browsed_by.is_empty() {
        rows.push(live_line(
            p,
            "drives/open",
            &icons::FOLDER_OPEN,
            format!("Open now on {}", net.browsed_by.join(", ")),
        ));
    }
    sections.push(section("share", None, group(p, "share", rows)));

    let theirs = if !net.can_show_drives {
        group(p, "theirs", vec![note(p, "none", "Other computers' files can't be shown on this one.")])
    } else {
        let rows: Vec<El> = net
            .computers
            .iter()
            .filter(|c| c.status == Status::Connected)
            .map(|c| {
                let computer = c.id;
                let key = computer.to_hex();
                let (detail, action) = match &c.drive {
                    None => ("Doesn't share its files".to_owned(), None),
                    Some(DriveState::Opening) => ("Adding it to Explorer…".to_owned(), None),
                    Some(DriveState::Ready(path)) => (
                        where_drive_is(&c.name, path),
                        Some(button_with(
                            p,
                            &format!("drive/open/{key}"),
                            "Open",
                            Some(&icons::FOLDER_OPEN),
                            Kind::Secondary,
                            act(move |s, _| s.with_node_apart(move |n| n.show_drive(computer))),
                        )),
                    ),
                    Some(DriveState::Failed(why)) => {
                        let hint =
                            if why.contains("WinFsp") { ": install it from winfsp.dev, then try again" } else { "" };
                        (
                            format!("Can't show its files: {why}{hint}"),
                            Some(button(
                                p,
                                &format!("drive/retry/{key}"),
                                "Try again",
                                Kind::Secondary,
                                act(move |s, _| s.with_node_apart(move |n| n.show_drive(computer))),
                            )),
                        )
                    }
                };
                let failed = matches!(c.drive, Some(DriveState::Failed(_)));
                let detail =
                    text(detail).w_full().wrap().font(ty::CAPTION).color(if failed { p.coral } else { p.text2 });
                let drive = el()
                    .size(32.0, 32.0)
                    .radius(8.0)
                    .continuous_corners()
                    .fill(if c.drive.is_some() { p.peer.alpha(0.16) } else { p.hover })
                    .center()
                    .a11y_hidden()
                    .child(icon(&icons::FILES, 18.0).color(if c.drive.is_some() { p.peer_text } else { p.text2 }));
                item(&format!("drive/{key}"), Some(drive), title(p, c.name.clone()), Some(detail), action)
            })
            .collect();
        if rows.is_empty() {
            group(p, "theirs", vec![note(p, "none", "No paired computer is connected.")])
        } else {
            group(p, "theirs", rows)
        }
    };
    sections.push(section(
        "theirs",
        Some(heading(
            p,
            "theirs",
            "Other computers' files",
            Some("A connected computer that shares its files shows up in Explorer, next to This PC, with its drives inside."),
        )),
        theirs,
    ));
    (None, sections)
}

// This computer

pub fn this_computer(s: &Ui, p: &Palette, net: &Snapshot) -> Page {
    let me = &net.me;
    // IPv4 is what people recognise; show IPv6 only when there's nothing else.
    let v4: Vec<String> = me.addresses.iter().filter(|a| a.is_ipv4()).map(IpAddr::to_string).collect();
    let addresses = if v4.is_empty() {
        me.addresses.iter().map(IpAddr::to_string).collect::<Vec<_>>().join(", ")
    } else {
        v4.join(", ")
    };
    let field = |key: &str, label: &str, value: String, mono: bool| {
        row()
            .key(format!("field/{key}"))
            .w_full()
            .min_h(48.0)
            .px(16.0)
            .py(10.0)
            .gap(16.0)
            .center_y()
            .child(text(label.to_owned()).w(120.0).font(ty::BODY).color(p.text2))
            .child(
                text(value)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap()
                    .align(Align::End)
                    .font(if mono { ty::MONO } else { ty::BODY })
                    .color(p.text)
                    .selectable(true),
            )
    };
    let fields = vec![
        field("name", "Name", me.name.clone(), false),
        field("id", "ID", me.id.short(), true),
        field("addresses", "Addresses", addresses, true),
        field("port", "Port", me.port.to_string(), true),
    ];
    (
        Some("How other computers running Otherdesk see this one.".into()),
        vec![
            section("me", None, group(p, "me", fields)),
            internet_section(s, p, net),
            updates_section(s, p),
            help_section(s, p),
        ],
    )
}

/// How a connected computer is reached, after "Connected".
fn link_words(link: Link) -> &'static str {
    match link {
        Link::Local => "Local network",
        Link::Ipv6 => "Internet, direct over IPv6",
        Link::Ipv4 => "Internet, direct over IPv4",
        Link::Relay => "Internet, through the relay",
    }
}

/// Why paired computers on other networks aren't reached, when the reason
/// is this computer's own internet setting.
fn internet_trouble(status: &InternetStatus) -> Option<String> {
    match status {
        InternetStatus::Off => {
            Some("Computers on other networks aren't reached: the internet is off on this computer.".into())
        }
        InternetStatus::Failed(why) | InternetStatus::Unreachable(why) => {
            Some(format!("Computers on other networks aren't reached: {why}."))
        }
        InternetStatus::Connecting | InternetStatus::Online => None,
    }
}

/// How paired computers on other networks are reached: not at all, through
/// number 0's public servers, or through a relay of one's own.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Via {
    Off,
    Public,
    Own,
}

/// Reaching paired computers that aren't on this network. Off until the
/// person turns it on, on each computer.
fn internet_section(s: &Ui, p: &Palette, net: &Snapshot) -> El {
    let setting = net.settings.internet.as_deref();
    let via = match setting {
        _ if s.own_relay => Via::Own,
        None => Via::Off,
        Some(N0_SERVERS) => Via::Public,
        Some(_) => Via::Own,
    };
    let options: Vec<(String, bool, Act)> = vec![
        (
            "Off".into(),
            via == Via::Off,
            act(|s, _| {
                s.own_relay = false;
                s.set_internet(None);
            }),
        ),
        (
            "Public servers".into(),
            via == Via::Public,
            act(|s, _| {
                s.own_relay = false;
                s.set_internet(Some(N0_SERVERS.into()));
            }),
        ),
        (
            "Your own relay".into(),
            via == Via::Own,
            act(|s, tx| {
                s.own_relay = true;
                tx.focus_when_shown("internet/relay", false);
            }),
        ),
    ];
    let about = match via {
        Via::Off => "Paired computers are reached on the local network only.",
        Via::Public => {
            "Through the public servers of number 0, the makers of iroh, which Otherdesk uses to cross the internet. They are meant for trying it out. All they see is what Otherdesk has already encrypted."
        }
        Via::Own => "Through a relay server you run (iroh-relay). Use the same one on each of your computers.",
    };
    let mut rows = vec![choice_row(
        p,
        "internet/via",
        "Reach paired computers on other networks",
        segmented(p, "via", "Reach paired computers on other networks", 124.0, options),
        Some(about),
    )];

    if via == Via::Own {
        let typed = s.relay.text.trim();
        let in_use = setting.is_some_and(|server| crate::relay_as_typed(server) == crate::relay_as_typed(typed));
        let field = text_input(&s.relay, ty::BODY)
            .key("internet/relay")
            .label("Relay address")
            .single_line()
            .grow(1.0)
            .min_w(0.0)
            .px(10.0)
            .py(5.0)
            .radius(6.0)
            .continuous_corners()
            .fill(p.track)
            .border(1.0, p.secondary_border)
            .focus_ring(2.0, 0.0, p.accent)
            .color(p.text)
            .placeholder("relay.example.com", p.text2)
            .caret(p.accent, p.accent.alpha(0.3))
            .on_edit(|s: &mut Ui| &mut s.relay)
            .on_submit(|s: &mut Ui, _| s.use_own_relay());
        let mut line = row().key("internet/own").w_full().px(16.0).py(12.0).gap(8.0).center_y().child(field);
        if !typed.is_empty() && !in_use {
            line =
                line.child(button(p, "internet/use", "Use this relay", Kind::Primary, act(|s, _| s.use_own_relay())));
        }
        rows.push(line);
        // Choosing it changes nothing by itself.
        let still = match setting {
            None => {
                Some("Nothing has changed yet: this computer stays off the internet until you use a relay's address.")
            }
            Some(N0_SERVERS) => {
                Some("Nothing has changed yet: the public servers stay in use until you use a relay's address.")
            }
            Some(_) => None,
        };
        if let Some(words) = still {
            rows.push(item("internet/still", None, caption(p, words).role("status"), None, None));
        }
    }

    let server = match setting {
        Some(N0_SERVERS) => "the public servers".to_owned(),
        Some(url) => crate::relay_as_typed(url).to_owned(),
        None => String::new(),
    };
    let status = match &net.me.internet {
        InternetStatus::Off => None,
        InternetStatus::Connecting => Some((Presence::Reaching, format!("Connecting to {server}…"), p.text2)),
        InternetStatus::Online => Some((
            Presence::Here,
            format!("Connected to {server}: paired computers reach this one from anywhere"),
            p.text,
        )),
        InternetStatus::Failed(why) => Some((Presence::Away, format!("Not working: {why}."), p.coral)),
        InternetStatus::Unreachable(why) => {
            Some((Presence::Away, format!("Not working: {why}. It keeps trying."), p.coral))
        }
    };
    if let Some((mark, words, color)) = status {
        rows.push(
            row()
                .key("internet/status")
                .role("status")
                .w_full()
                .min_h(44.0)
                .px(16.0)
                .py(12.0)
                .gap(9.0)
                .child(el().h(19.0).center().child(presence(p, mark)))
                .child(text(words).grow(1.0).min_w(0.0).wrap().font(ty::BODY).color(color)),
        );
    }
    section(
        "internet",
        Some(heading(
            p,
            "internet",
            "Over the internet",
            Some("For paired computers that aren't on this network. Turn it on on each of them."),
        )),
        group(p, "internet", rows),
    )
}

/// This build's version, what GitHub last said and what can be done about it.
fn updates_section(s: &Ui, p: &Palette) -> El {
    let u = &s.update;
    let newer = u.release.as_ref();
    let caption_words = match (newer, &u.download) {
        _ if u.checking => "Checking for updates…".to_owned(),
        (Some(r), Download::Downloading { received, total }) => {
            let percent = (received.saturating_mul(100) / (*total).max(1)).min(99);
            format!("Downloading Otherdesk {}… {percent}%", r.version)
        }
        (Some(r), Download::Ready { .. }) => {
            format!("Otherdesk {} is downloaded. Restart Otherdesk to start using it.", r.version)
        }
        (Some(r), Download::Failed(e)) => {
            format!("Otherdesk {} is available. It couldn't be downloaded here: {e}.", r.version)
        }
        // About to download it by itself.
        (Some(r), Download::Idle) if u.automatic && r.verifiable_setup().is_some() => {
            format!("Otherdesk {} is available.", r.version)
        }
        (Some(r), Download::Idle) => format!("Otherdesk {} is available. Download it and run its setup.", r.version),
        (None, _) => match &u.error {
            Some(e) => format!("Couldn't check for updates: {e}."),
            None if u.checked => "Up to date.".to_owned(),
            None => "Otherdesk looks for updates on GitHub by itself.".to_owned(),
        },
    };
    let open_page = |key: &str, label: &str, kind: Kind, page: String| {
        button(
            p,
            key,
            label,
            kind,
            act(move |_, tx| {
                let _ = tx.open_url(&page);
            }),
        )
    };
    let mut actions = row().gap(4.0).center_y();
    // What changed in the version running; a newer one's notes are on its
    // release page.
    if newer.is_none() && s.notes.is_some() {
        actions = actions.child(button(p, "whats-new/open", "What's new", Kind::Quiet, act(|s, _| s.whats_new = true)));
    }
    let actions = match (newer, &u.download) {
        (Some(r), Download::Ready { .. }) => actions
            .child(open_page("updates/notes", "What's new", Kind::Quiet, r.page.clone()))
            .child(button(p, "updates/restart", "Restart to update", Kind::Primary, act(|s, _| s.restart_to_update()))),
        (Some(r), Download::Downloading { .. }) => {
            actions.child(open_page("updates/notes", "What's new", Kind::Quiet, r.page.clone()))
        }
        // The release page has the notes and the setup.
        (Some(r), Download::Idle | Download::Failed(_)) => {
            actions.child(open_page("updates/download", "Download", Kind::Secondary, r.page.clone()))
        }
        (None, _) if !u.checking => actions.child(button(
            p,
            "updates/check",
            "Check now",
            Kind::Secondary,
            act(|s, _| {
                if let Some(updates) = &s.updates {
                    updates.check_now();
                }
            }),
        )),
        _ => actions,
    };
    section(
        "updates",
        Some(heading(p, "updates", "Updates", None)),
        group(
            p,
            "updates",
            vec![item(
                "updates/version",
                Some(icon(&icons::UPDATE, 18.0).color(p.text2).a11y_hidden()),
                title(p, format!("Otherdesk {}", otherdesk_update::CURRENT)),
                Some(text(caption_words).w_full().wrap().font(ty::CAPTION).color(p.text2)),
                Some(actions),
            )],
        ),
    )
}

/// What to look at, or send to someone who helps, when something fails.
fn help_section(s: &Ui, p: &Palette) -> El {
    let actions =
        row().gap(4.0).center_y().child(button(p, "help/logs", "Open logs", Kind::Quiet, act(open_logs))).child(
            button(
                p,
                "help/copy",
                if s.copied { "Copied" } else { "Copy diagnostics" },
                Kind::Secondary,
                act(|s, tx| tx.copy_then(diagnostics::report(s), |s: &mut Ui, done, _| s.copied = done.is_ok())),
            ),
        );
    section(
        "help",
        Some(heading(p, "help", "If something goes wrong", None)),
        group(
            p,
            "help",
            vec![item(
                "help/logs-row",
                None,
                title(p, "Logs"),
                Some(caption(
                    p,
                    "What Otherdesk did and what failed. They stay on this computer, without what you copy or type. Diagnostics are the last of them with your settings. Names and addresses of computers are taken out, but read them before you send them.",
                )),
                Some(actions),
            )],
        ),
    )
}

/// Shows the folder with the logs.
pub fn open_logs(s: &mut Ui, tx: &mut Tx) {
    if let Some(dir) = log::dir()
        && let Err(e) = tx.open_path(dir)
    {
        s.error = Some(format!("Couldn't open the logs: {e}. They are in {}.", dir.display()));
    }
}

/// Whether a computer's files are shown as a drive letter, like `Z:`,
/// rather than in a folder of their own.
fn is_letter(path: &str) -> bool {
    let path = path.trim_end_matches('\\');
    path.len() == 2 && path.ends_with(':')
}

/// Where Explorer shows a computer's files, said for people.
fn where_drive_is(name: &str, path: &str) -> String {
    if is_letter(path) { format!("In This PC as {path}") } else { format!("In Explorer as {name}, next to This PC") }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    use otherdesk_core::VideoFormat;
    use std::time::Duration;

    #[test]
    fn service_stream_has_diagnostics_without_a_connected_session() {
        let mut ui = Ui::new();
        crate::scene_screen_service(&mut ui);
        let mut net = ui.net.take().unwrap();
        let p = Palette::new(false);
        assert_eq!(net.computers[0].status, Status::Paired);
        assert!(net.computers[0].latency.is_none());
        assert!(connections_section(&ui, &p, &net).is_some());
        net.computers[0].streaming = None;
        assert!(connections_section(&ui, &p, &net).is_none());
        net.computers[0].status = Status::Connected;
        assert!(connections_section(&ui, &p, &net).is_some());
    }

    #[test]
    fn gaming_is_video_only_and_manual_quality_stays_visible() {
        let mut stream = StreamSettings::default();
        stream.set_profile(StreamProfile::Gaming);
        assert!(profile_caption(&stream).contains("Game in the viewer"));
        stream.quality = StreamQuality::Lossless;
        assert!(profile_caption(&stream).contains("Lossless"));
        stream.quality = StreamQuality::Saver;
        assert!(profile_caption(&stream).contains("Data saver"));
    }

    #[test]
    fn no_estimated_chroma_or_timing_on_partial_readings() {
        let mut stream = Streaming { picture: Some((800, 600, VideoCodec::Av1)), ..Streaming::default() };
        let details = stream_details(&stream);
        assert!(details.contains(&("Format", "AV1".to_owned())));
        assert!(!details.iter().any(|(name, value)| name.contains("p95") || value.contains("target")));
        stream.format = Some(VideoFormat { codec: VideoCodec::Lossless, full_chroma: false });
        let details = stream_details(&stream);
        assert!(!details.iter().any(|(name, value)| *name == "Acceleration" || value.contains("4:2:0")));
    }

    #[test]
    fn host_and_local_queues_are_distinct_from_stream_round_trip() {
        let ms = Duration::from_millis;
        let details = stream_details(&Streaming {
            format: Some(VideoFormat { codec: VideoCodec::Hevc, full_chroma: true }),
            encoder: Engine::Mixed,
            decoder: Engine::Hardware,
            target_fps: Some(90),
            pictures_per_second: 78.5,
            latency: Some(otherdesk_core::Latency { round_trip: ms(38), jitter: ms(7) }),
            source_interval_p95: Some(ms(13)),
            interval_p99: Some(ms(24)),
            present_queue_p95: Some(ms(5)),
            present_p95: Some(ms(2)),
            ..Streaming::default()
        });
        let value = |label: &str| &details.iter().find(|(name, _)| *name == label).unwrap().1;
        assert_eq!(value("Format"), "HEVC · 4:4:4 · 2 streams");
        assert_eq!(value("Acceleration"), "Host encoder: mixed · local decoder: hardware");
        assert_eq!(value("Frame rate"), "78.5 fps shown · 90 fps target");
        assert!(value("Stream round trip").contains("38 ms"));
        assert_eq!(value("Frame intervals"), "Host p95 13 ms · local p99 24 ms");
        assert_eq!(value("Local display p95"), "Queue 5 ms · Present call 2 ms");
    }
}
