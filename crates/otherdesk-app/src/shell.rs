//! The window around the pages: the titlebar, the sidebar that moves
//! between them, and the sheet they're shown on.
//!
//! On Windows 11 the titlebar and the sidebar sit on Mica, the desktop's own
//! material, and only the page is opaque. A computer asking to pair takes the
//! sheet over, whatever page is open.

use otherdesk_core::Snapshot;
use otherdesk_update::Offer;
use rune::tok::motion;
use rune::{Align, ChromeInsets, Color, Cx, El, ScrollSpec, Transition, col, el, icon, row, text};

use crate::icons;
use crate::pages;
use crate::pairing::Asking;
use crate::theme::{Palette, ty};
use crate::whats_new;
use crate::widgets::{Kind, Presence, act, button, presence};
use crate::{Ui, sentence};

/// The window draws its own titlebar instead of Windows' (see `main`), this
/// many points tall, with the caption buttons Rune draws at its trailing end.
pub const TITLEBAR_HEIGHT: f32 = 44.0;

const SIDEBAR_W: f32 = 228.0;
const SIDEBAR_COMPACT_W: f32 = 60.0;
const NAV_H: f32 = 36.0;
const NAV_GAP: f32 = 2.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Overview,
    Screen,
    Clipboard,
    Files,
    ThisComputer,
}

impl Page {
    pub const ALL: [Page; 5] = [Page::Overview, Page::Screen, Page::Clipboard, Page::Files, Page::ThisComputer];

    pub fn name(self) -> &'static str {
        match self {
            Page::Overview => "Overview",
            Page::Screen => "Screen & streaming",
            Page::Clipboard => "Clipboard",
            Page::Files => "Files",
            Page::ThisComputer => "This computer",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Page::Overview => "overview",
            Page::Screen => "screen",
            Page::Clipboard => "clipboard",
            Page::Files => "files",
            Page::ThisComputer => "this-computer",
        }
    }

    fn icon(self) -> &'static rune::Icon {
        match self {
            Page::Overview => &icons::OVERVIEW,
            Page::Screen => &icons::SCREEN,
            Page::Clipboard => &icons::CLIPBOARD,
            Page::Files => &icons::FILES,
            Page::ThisComputer => &icons::THIS_COMPUTER,
        }
    }
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let p = Palette::new(cx.system_dark());
    cx.caption_color(p.text);
    let mica = cx.window_backdrop().is_active() && s.focused;
    let (width, _) = cx.window_size();
    let compact = width < 760.0;
    let insets = cx.chrome_insets();

    col()
        .key("window")
        .w_full()
        .h_full()
        .fill(if mica { Color::TRANSPARENT } else { p.window })
        .child(titlebar(s, &p, insets, compact))
        .child(row().key("body").w_full().grow(1.0).min_h(0.0).child(sidebar(s, &p, compact)).child(sheet(s, &p)))
}

/// Drags the window, double-click maximizes, right-click opens the window
/// menu. Only the logo and the name: the page says where you are.
fn titlebar(s: &Ui, p: &Palette, insets: ChromeInsets, compact: bool) -> El {
    let mut bar = row()
        .key("titlebar")
        .w_full()
        .h(TITLEBAR_HEIGHT)
        .pl(insets.leading + if compact { 22.0 } else { 20.0 })
        .pr(insets.trailing)
        .gap(10.0)
        .center_y()
        .window_drag()
        .child(el().key("logo").size(16.0, 16.0).pixels(&s.logo).a11y_hidden());
    if !compact {
        bar = bar.child(text("Otherdesk").key("title").font(ty::APP).color(p.text2));
    }
    bar
}

fn sidebar(s: &Ui, p: &Palette, compact: bool) -> El {
    let w = if compact { SIDEBAR_COMPACT_W } else { SIDEBAR_W };
    let pad = 10.0;
    let current = Page::ALL.iter().position(|&pg| pg == s.page).unwrap_or(0);

    // The selection is one shape that slides from page to page, drawn under
    // the items rather than inside them.
    let mut nav = col().key("nav").role("tablist").label("Pages").w_full().gap(NAV_GAP).motion(motion::SNAPPY).child(
        el().key("selection")
            .pin(Some(0.0), Some(current as f32 * (NAV_H + NAV_GAP)), Some(0.0), None)
            .h(NAV_H)
            .radius(7.0)
            .continuous_corners()
            .fill(p.selection)
            .lead(motion::LEAD, motion::DEFAULT)
            .a11y_hidden(),
    );
    for (i, &page) in Page::ALL.iter().enumerate() {
        nav = nav.child(nav_item(s, p, page, i == current, compact));
    }

    let mut bar = col().key("sidebar").w(w).h_full().px(pad).pt(6.0).pb(14.0).gap(2.0).child(nav).child(el().grow(1.0));
    if let Some(net) = &s.net
        && !compact
    {
        bar = bar.child(
            row()
                .key("me")
                .px(10.0)
                .gap(8.0)
                .center_y()
                .help("This computer's name on the network")
                .child(icon(&icons::THIS_COMPUTER, 14.0).color(p.text3).a11y_hidden())
                .child(text(net.me.name.clone()).font(ty::CAPTION).color(p.text3).truncate()),
        );
    }
    bar
}

fn nav_item(s: &Ui, p: &Palette, page: Page, selected: bool, compact: bool) -> El {
    let ink = if selected { p.text } else { p.text2 };
    let mut item = row()
        .key(page.key())
        .role("tab")
        .label(page.name())
        .checked(selected)
        .focusable(true)
        .w_full()
        .h(NAV_H)
        .px(if compact { 0.0 } else { 10.0 })
        .gap(12.0)
        .center_y()
        .radius(7.0)
        .continuous_corners()
        .hover(if selected { Color::TRANSPARENT } else { p.hover })
        .press(p.press)
        .on_press_tx(move |s: &mut Ui, _| {
            s.go(page);
        })
        .child(icon(page.icon(), 16.0).color(ink).a11y_hidden());
    if compact {
        item = item.center().help(page.name());
    } else {
        item = item.child(text(page.name()).grow(1.0).font(ty::NAV).color(ink).truncate().a11y_hidden());
    }
    // A mark beside a page that needs a look: someone is pairing, or another
    // computer is watching this screen or has its files open.
    let mark = match (&s.net, page) {
        (_, Page::Overview) if s.pairing.any() => Some(p.accent),
        (Some(net), Page::Screen) if !net.watched_by.is_empty() => Some(p.amber),
        (Some(net), Page::Files) if !net.browsed_by.is_empty() => Some(p.amber),
        (_, Page::ThisComputer) if s.update.offer().is_some() => Some(p.accent),
        _ => None,
    };
    if let Some(color) = mark {
        let dot = el().key("mark").size(6.0, 6.0).radius(3.0).fill(color).a11y_hidden();
        item = if compact { item.child(dot.absolute(34.0, 9.0)) } else { item.child(dot) };
    }
    item
}

/// The opaque page set into the window, its top-leading corner rounded.
fn sheet(s: &Ui, p: &Palette) -> El {
    let body = match (&s.net, s.net.as_ref().and_then(|net| s.pairing.asking(net))) {
        (_, Some(asking)) => pairing_dialog(s, p, &asking),
        (Some(_), None) if s.whats_new => whats_new::view(s, p),
        (Some(net), None) => page(s, p, net),
        (None, None) => starting(s, p),
    };
    col()
        .key("sheet")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .fill(p.sheet)
        .corners([10.0, 0.0, 0.0, 0.0])
        .border_sides([1.0, 0.0, 0.0, 1.0], p.sheet_edge)
        .clip_rounded(10.0)
        .child(col().key("scroll").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default()).child(body))
}

/// What went wrong last, until it's put away, something else is asked or
/// another page opens.
fn error_line(p: &Palette, error: &str) -> El {
    row()
        .key("error")
        .role("alert")
        .w_full()
        .pl(14.0)
        .pr(8.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .radius(8.0)
        .fill(p.coral.alpha(0.1))
        .border(1.0, p.coral.alpha(0.25))
        .child(icon(&icons::WARNING, 16.0).color(p.coral).a11y_hidden())
        .child(text(error.to_owned()).grow(1.0).min_w(0.0).wrap().font(ty::BODY).color(p.text))
        .child(button(p, "error/dismiss", "Dismiss", Kind::Quiet, act(|s, _| s.error = None)))
}

/// A newer Otherdesk: "Restart to update" once it's downloaded and checked,
/// "Download" when this copy can't install it by itself. "Not now" puts
/// this version away.
fn update_strip(p: &Palette, offer: &Offer) -> El {
    let (words, action) = if offer.ready {
        (
            format!("Otherdesk {} is ready. Restart Otherdesk to start using it.", offer.version),
            button(p, "update/restart", "Restart to update", Kind::Primary, act(|s, _| s.restart_to_update())),
        )
    } else {
        let page = offer.page.clone();
        (
            format!("Otherdesk {} is available.", offer.version),
            button(
                p,
                "update/download",
                "Download",
                Kind::Secondary,
                act(move |_, tx| {
                    let _ = tx.open_url(&page);
                }),
            ),
        )
    };
    row()
        .key("update")
        .role("status")
        .w_full()
        .pl(14.0)
        .pr(8.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .fill(p.accent.alpha(0.08))
        .border(1.0, p.accent.alpha(0.22))
        .child(icon(&icons::UPDATE, 16.0).color(p.accent).a11y_hidden())
        .child(text(words).grow(1.0).min_w(0.0).wrap().font(ty::BODY).color(p.text))
        .child(
            row()
                .gap(4.0)
                .center_y()
                .child(button(
                    p,
                    "update/dismiss",
                    "Not now",
                    Kind::Quiet,
                    act(|s, _| {
                        if let Some(updates) = &s.updates {
                            updates.dismiss();
                        }
                    }),
                ))
                .child(action),
        )
}

/// Sharing is paused, on every page: what that covers, and the way back.
fn paused_strip(p: &Palette, net: &Snapshot) -> El {
    let mut words = "Screen and file sharing is paused.".to_owned();
    if net.me.clipboard {
        words.push_str(" Copied text and images still go to connected computers.");
    }
    row()
        .key("paused")
        .role("status")
        .w_full()
        .pl(14.0)
        .pr(8.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .fill(p.hover)
        .border(1.0, p.group_border)
        .child(icon(&icons::PAUSE, 16.0).color(p.text2).a11y_hidden())
        .child(text(words).grow(1.0).min_w(0.0).wrap().font(ty::BODY).color(p.text))
        .child(button(p, "paused/resume", "Resume", Kind::Secondary, act(|s, _| s.resume())))
}

fn page(s: &Ui, p: &Palette, net: &Snapshot) -> El {
    let (subtitle, sections) = match s.page {
        Page::Overview => pages::overview(s, p, net),
        Page::Screen => pages::screen(s, p, net),
        Page::Clipboard => pages::clipboard(s, p, net),
        Page::Files => pages::files(s, p, net),
        Page::ThisComputer => pages::this_computer(s, p, net),
    };

    // The page's name stays at the top while the page scrolls under it.
    let mut header = col()
        .key("header")
        .w_full()
        .px(36.0)
        .pt(26.0)
        .pb(14.0)
        .gap(4.0)
        .sticky_top(0.0)
        .paint_order(2)
        .corners([10.0, 0.0, 0.0, 0.0])
        .fill(p.sheet)
        .border_sides([1.0, 0.0, 0.0, 1.0], p.sheet_edge)
        .child(text(s.page.name()).role("heading").font(ty::TITLE).color(p.text));
    if let Some(sub) = subtitle {
        header = header.child(text(sub).w_full().wrap().font(ty::BODY).color(p.text2));
    }

    let mut content = col().key("sections").w_full().max_w(760.0).px(36.0).pt(10.0).pb(40.0).gap(30.0);
    if let Some(offer) = s.update.offer() {
        content = content.child(update_strip(p, &offer));
    }
    if let Some(error) = &s.error {
        content = content.child(error_line(p, error));
    }
    if s.paused().is_some() {
        content = content.child(paused_strip(p, net));
    }
    for sec in sections {
        content = content.child(sec);
    }
    col()
        .key(format!("page/{}", s.page.key()))
        .w_full()
        .transition(Transition::offset(0.0, 8.0).combined(Transition::opacity()))
        .child(header)
        .child(content)
}

/// Before the first look at the network, and when there is none because
/// Otherdesk couldn't start.
fn starting(s: &Ui, p: &Palette) -> El {
    let c = col().key("starting").w_full().px(36.0).pt(26.0).gap(14.0);
    let Some(why) = &s.failed else {
        return c.child(text("Starting…").font(ty::BODY).color(p.text2));
    };
    let mut c = c.max_w(640.0);
    if let Some(error) = &s.error {
        c = c.child(error_line(p, error));
    }
    c.child(text("Otherdesk couldn't start").role("heading").font(ty::TITLE).color(p.text))
        .child(
            col()
                .key("why")
                .role("alert")
                .w_full()
                .gap(8.0)
                .child(text(sentence(why)).w_full().wrap().font(ty::BODY).color(p.text))
                .child(
                    text("Until it starts, this computer can't see the others, and they can't see it.")
                        .w_full()
                        .wrap()
                        .font(ty::BODY)
                        .color(p.text2),
                ),
        )
        .child(
            row()
                .key("actions")
                .mt(6.0)
                .gap(8.0)
                .child(button(p, "retry", "Try again", Kind::Primary, act(|s, _| s.retry())))
                .child(button(p, "failed/logs", "Open logs", Kind::Secondary, act(pages::open_logs))),
        )
}

/// "Pair with X?": the code to compare, large, and where each computer is
/// in confirming it. The pages wait behind it: Escape cancels, as Cancel
/// does. The code has focus first, so that a key pressed as it appears
/// can't confirm it.
fn pairing_dialog(s: &Ui, p: &Palette, asking: &Asking) -> El {
    let &Asking { computer: c, code, here, there, behind } = asking;
    let id = c.id;
    let key = id.to_hex();
    let digits = code.to_string();
    let spaced = if digits.len() == 6 { format!("{} {}", &digits[..3], &digits[3..]) } else { digits };

    let message = if here {
        format!("Waiting for {} to confirm…", c.name)
    } else {
        format!("Check that {} shows the same code, then confirm on both computers.", c.name)
    };

    let step = |who: String, done: bool| {
        let mark = if done {
            icon(&icons::CHECK, 14.0).color(p.peer_text)
        } else {
            el().size(14.0, 14.0).center().child(presence(p, Presence::Reaching))
        };
        row().gap(8.0).center_y().child(mark.a11y_hidden()).child(text(who).font(ty::CAPTION).color(if done {
            p.text
        } else {
            p.text2
        }))
    };

    let mut actions = row().key("actions").gap(8.0).center();
    if !here {
        actions = actions.child(button(
            p,
            &format!("confirm/{key}"),
            "Codes match",
            Kind::Primary,
            act(move |s, _| s.confirm_pairing(id, code)),
        ));
    }
    actions = actions.child(button(
        p,
        &format!("reject/{key}"),
        "Cancel",
        Kind::Secondary,
        act(move |s, _| s.decline_pairing(id)),
    ));

    let mut col_ = col()
        .key(format!("pairing/{key}"))
        .role("dialog")
        .label(format!("Pair with {}", c.name))
        .modal_tx(false, move |s: &mut Ui, _| s.decline_pairing(id))
        .modal_scope("body")
        .w_full()
        .pt(72.0)
        .pb(40.0)
        .px(36.0)
        .center();
    if let Some(error) = &s.error {
        col_ = col_.child(error_line(p, error).max_w(440.0).mb(24.0));
    }
    col_ = col_
        .child(el().key("logo").size(40.0, 40.0).pixels(&s.logo).a11y_hidden())
        .child(text(format!("Pair with {}?", c.name)).key("prompt").mt(20.0).font(ty::PROMPT).color(p.text))
        .child(
            text(message).key("message").mt(8.0).max_w(380.0).wrap().align(Align::Center).font(ty::BODY).color(p.text2),
        )
        .child(
            row()
                .key("code")
                .mt(28.0)
                .px(32.0)
                .py(14.0)
                .radius(14.0)
                .continuous_corners()
                .fill(p.group)
                .border(1.0, p.group_border)
                .role("text")
                .label(format!("Code {spaced}"))
                .focusable(true)
                .autofocus()
                .focus_ring(2.0, 2.0, p.accent)
                .child(text(spaced).font(ty::CODE).color(p.text).selectable(true)),
        )
        .child(
            row()
                .key("steps")
                .mt(18.0)
                .gap(20.0)
                .child(step("This computer".into(), here))
                .child(step(c.name.clone(), there)),
        )
        .child(actions.mt(28.0));
    if behind > 0 {
        let words = if behind == 1 {
            "1 more computer wants to pair. It shows next.".to_owned()
        } else {
            format!("{behind} more computers want to pair. They show next.")
        };
        col_ = col_.child(text(words).key("behind").role("status").mt(24.0).font(ty::CAPTION).color(p.text2));
    }
    col_
}
