//! The window's building blocks: groups of rows, switches, segmented
//! choices, buttons and the small marks that say whether a computer is there.

use rune::tok::motion;
use rune::{Color, El, Icon, Tx, col, el, icon, row, text};

use crate::Ui;
use crate::theme::{Palette, ty};

/// What a press does.
pub type Act = Box<dyn Fn(&mut Ui, &mut Tx)>;

pub fn act(f: impl Fn(&mut Ui, &mut Tx) + 'static) -> Act {
    Box::new(f)
}

const ROW_PX: f32 = 16.0;

/// A heading over a group, with an optional line under it.
pub fn heading(p: &Palette, key: &str, title: &str, about: Option<&str>) -> El {
    let mut c = col()
        .key(format!("{key}/heading"))
        .w_full()
        .gap(3.0)
        .child(text(title.to_owned()).role("heading").font(ty::HEADING).color(p.text));
    if let Some(about) = about {
        c = c.child(text(about.to_owned()).w_full().wrap().font(ty::CAPTION).color(p.text2));
    }
    c
}

/// A section of the page: a heading and what goes under it.
pub fn section(key: &str, heading: Option<El>, body: El) -> El {
    let mut c = col().key(key.to_owned()).w_full().gap(10.0);
    if let Some(h) = heading {
        c = c.child(h);
    }
    c.child(body)
}

/// Rows on one rounded sheet, parted by hairlines that stop short of the
/// leading edge.
pub fn group(p: &Palette, key: &str, rows: Vec<El>) -> El {
    let mut g = col()
        .key(format!("{key}/group"))
        .w_full()
        .fill(p.group)
        .radius(10.0)
        .continuous_corners()
        .border(1.0, p.group_border)
        .clip_rounded(10.0);
    if !p.dark {
        g = g.shadow(1.0, 2.0, Color { a: 0.035, ..Color::BLACK });
    }
    for (i, r) in rows.into_iter().enumerate() {
        if i > 0 {
            g = g.child(el().key(format!("sep{i}")).h(1.0).ml(ROW_PX).fill(p.hair).a11y_hidden());
        }
        g = g.child(r);
    }
    g
}

/// One line of a group: something leading, a title with a caption under it,
/// and controls at the trailing end.
pub fn item(key: &str, leading: Option<El>, title: El, caption: Option<El>, trailing: Option<El>) -> El {
    let mut words = col().grow(1.0).min_w(0.0).gap(2.0).child(title);
    if let Some(c) = caption {
        words = words.child(c);
    }
    let mut r = row().key(key.to_owned()).w_full().min_h(52.0).px(ROW_PX).py(10.0).gap(12.0).center_y();
    if let Some(l) = leading {
        r = r.child(l);
    }
    r = r.child(words);
    if let Some(t) = trailing {
        r = r.child(t);
    }
    r
}

pub fn title(p: &Palette, s: impl Into<String>) -> El {
    text(s.into()).font(ty::BODY).color(p.text).truncate()
}

pub fn caption(p: &Palette, s: impl Into<String>) -> El {
    text(s.into()).w_full().wrap().font(ty::CAPTION).color(p.text2)
}

/// A row that turns something on or off: the whole row is the switch.
pub fn switch_row(p: &Palette, key: &str, label: &str, about: Option<El>, on: bool, flip: Act) -> El {
    item(key, None, title(p, label), about, Some(switch(p, on).a11y_hidden()))
        .role("switch")
        .label(label.to_owned())
        .checked(on)
        .focusable(true)
        .hover(p.hover)
        .press(p.press)
        .on_press_tx(flip)
}

/// A switch that can't be used while sharing is paused: `on` is what it goes
/// back to.
pub fn paused_row(p: &Palette, key: &str, label: &str, on: bool) -> El {
    let words = if on { "Paused. It turns on again when you resume." } else { "Off. It stays off when you resume." };
    item(key, None, title(p, label), Some(caption(p, words)), Some(switch(p, false).a11y_hidden()))
        .role("switch")
        .label(format!("{label}. {words}"))
        .checked(false)
        .disabled(true)
}

fn switch(p: &Palette, on: bool) -> El {
    let (w, h, k) = (40.0, 22.0, 16.0);
    let inset = (h - k) / 2.0;
    el().key("switch")
        .size(w, h)
        .radius(h / 2.0)
        .fill(if on { p.accent } else { p.switch_off })
        .motion(motion::SNAPPY)
        .child(
            el().key("knob")
                .size(k, k)
                .absolute(if on { w - k - inset } else { inset }, inset)
                .radius(k / 2.0)
                .fill(p.knob)
                .shadow(1.0, 2.0, p.edge),
        )
}

/// A row with a choice under its title: a label, the control, and what the
/// current choice means.
pub fn choice_row(p: &Palette, key: &str, label: &str, control: El, about: Option<&str>) -> El {
    let mut c = col().key(key.to_owned()).w_full().px(ROW_PX).py(14.0).gap(10.0).child(title(p, label)).child(control);
    if let Some(about) = about {
        c = c.child(caption(p, about).key("about"));
    }
    c
}

/// Choices side by side on a track, the chosen one lifted; the lift slides
/// to a new choice.
pub fn segmented(p: &Palette, key: &str, label: &str, seg_w: f32, options: Vec<(String, bool, Act)>) -> El {
    let (h, pad) = (30.0, 2.0);
    let n = options.len();
    let chosen = options.iter().position(|(_, on, _)| *on).unwrap_or(0);
    let mut segs = row().key("segments");
    for (i, (name, selected, act)) in options.into_iter().enumerate() {
        segs = segs.child(
            el().key(format!("seg{i}"))
                .role("radio")
                .label(name.clone())
                .checked(selected)
                .position_in_set(i + 1, n)
                .focusable(true)
                .size(seg_w, h - 2.0 * pad)
                .center()
                .radius(6.0)
                .hover(if selected { Color::TRANSPARENT } else { p.hover })
                .on_press_tx(act)
                .child(text(name).font(ty::SMALL).color(if selected { p.text } else { p.text2 }).a11y_hidden()),
        );
    }
    let mut thumb = el()
        .key("thumb")
        .size(seg_w, h - 2.0 * pad)
        .absolute(pad + chosen as f32 * seg_w, pad)
        .radius(6.0)
        .fill(p.thumb)
        .lead(motion::LEAD, motion::DEFAULT)
        .a11y_hidden();
    thumb = if p.dark {
        thumb.border(1.0, Color::WHITE.alpha(0.06))
    } else {
        thumb.shadow(1.0, 2.0, p.shadow).shadow(0.0, 0.5, p.edge)
    };
    // One stop for Tab: the arrow keys go from choice to choice.
    el().key(key.to_owned())
        .role("radiogroup")
        .label(label.to_owned())
        .focus_group()
        .size(seg_w * n as f32 + 2.0 * pad, h)
        .padding(pad)
        .radius(8.0)
        .fill(p.track)
        .motion(motion::SNAPPY)
        .child(thumb)
        .child(segs)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The one thing to do here.
    Primary,
    Secondary,
    /// Text that acts, for what's rarely wanted.
    Quiet,
}

pub fn button(p: &Palette, key: &str, label: &str, kind: Kind, act: Act) -> El {
    button_with(p, key, label, None, kind, act)
}

pub fn button_with(p: &Palette, key: &str, label: &str, glyph: Option<&'static Icon>, kind: Kind, act: Act) -> El {
    let (fill, ink) = match kind {
        Kind::Primary => (p.accent, p.on_accent),
        Kind::Secondary => (p.secondary, p.text),
        Kind::Quiet => (Color::TRANSPARENT, p.text2),
    };
    let mut b = row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .h(30.0)
        .px(if kind == Kind::Quiet { 10.0 } else { 14.0 })
        .gap(6.0)
        .center()
        .radius(6.0)
        .continuous_corners()
        .fill(fill)
        .press_scale(0.97)
        .on_press_tx(act);
    b = match kind {
        Kind::Primary => b.hover(Color::WHITE.alpha(0.1)).press(Color::BLACK.alpha(0.1)).shadow(1.0, 2.0, p.edge),
        Kind::Secondary => b.border(1.0, p.secondary_border).hover(p.hover).press(p.press),
        Kind::Quiet => b.hover(p.hover).press(p.press),
    };
    if let Some(g) = glyph {
        b = b.child(icon(g, 15.0).color(ink).a11y_hidden());
    }
    b.child(text(label.to_owned()).font(ty::BUTTON).color(ink).a11y_hidden())
}

/// Whether a computer is there: a filled dot when connected, a broken ring
/// while it's being reached, an empty ring when it isn't there.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Here,
    Reaching,
    Away,
}

pub fn presence(p: &Palette, state: Presence) -> El {
    let d = el().size(8.0, 8.0).radius(4.0).a11y_hidden();
    match state {
        Presence::Here => d.fill(p.peer),
        Presence::Reaching => d.border(1.5, p.text2).border_dash(2.0, 1.6),
        Presence::Away => d.border(1.5, p.text3),
    }
}

/// A signal meter: four bars rising left to right, `bars` of them filled.
pub fn signal_meter(p: &Palette, bars: u8) -> El {
    let mut meter = row().gap(2.0).items_end().h(12.0).a11y_hidden();
    for i in 0..4u8 {
        let h = 3.0 * f32::from(i + 1);
        meter = meter.child(el().size(3.0, h).radius(1.0).fill(if i < bars { p.text2 } else { p.hair }));
    }
    meter
}

/// A small square holding a computer's icon: tinted when it's the other
/// computer and connected.
pub fn computer_tile(p: &Palette, connected: bool) -> El {
    let (fill, ink) = if connected { (p.peer.alpha(0.16), p.peer_text) } else { (p.hover, p.text2) };
    el().size(32.0, 32.0)
        .radius(8.0)
        .continuous_corners()
        .fill(fill)
        .center()
        .a11y_hidden()
        .child(icon(&crate::icons::THIS_COMPUTER, 18.0).color(ink))
}

/// A line that says someone else is using this computer right now.
pub fn live_line(p: &Palette, key: &str, glyph: &'static Icon, words: String) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .px(ROW_PX)
        .py(12.0)
        .gap(10.0)
        .center_y()
        .role("status")
        .child(icon(glyph, 16.0).color(p.amber).a11y_hidden())
        .child(text(words).grow(1.0).min_w(0.0).wrap().font(ty::BODY).color(p.amber))
}
