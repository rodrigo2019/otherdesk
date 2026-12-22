//! Finding computers that don't show by themselves: what may be in the way,
//! and connecting to an address typed by the person.

use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::Duration;

use otherdesk_core::{DeviceId, Snapshot, Status};
use otherdesk_proto::DEFAULT_PORT;
use rune::{El, TextEdit, col, el, icon, row, text, text_input};

use crate::icons;
use crate::theme::{Palette, ty};
use crate::widgets::{Kind, act, button, caption, item, title};
use crate::{Ui, log};

/// How long to look before saying what may be in the way.
pub const LOOKING: Duration = Duration::from_secs(10);
/// How long an address has to answer at all.
const ANSWER: Duration = Duration::from_secs(4);
/// How long what answered has to turn out to be an Otherdesk.
const PAIRING: Duration = Duration::from_secs(12);

#[derive(Default)]
pub struct Find {
    /// Looked for [`LOOKING`] since Otherdesk started.
    pub looked_long: bool,
    /// The help is open though there are other computers to see.
    pub open: bool,
    /// The address as typed.
    pub address: TextEdit,
    pub trying: Trying,
    /// Tells one try from the next: a late answer to an old one is nothing.
    attempt: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Trying {
    #[default]
    No,
    /// The address being tried.
    Now(String),
    Failed(String),
}

/// An address as people type it: the port is only needed when it isn't the
/// usual one.
pub fn parse(typed: &str) -> Option<SocketAddr> {
    let typed = typed.trim();
    let bare = typed.strip_prefix('[').and_then(|t| t.strip_suffix(']')).unwrap_or(typed);
    let addr =
        typed.parse().ok().or_else(|| bare.parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, DEFAULT_PORT)))?;
    (addr.port() != 0 && !addr.ip().is_unspecified() && !addr.ip().is_multicast()).then_some(addr)
}

/// This computer's addresses as another one's person types them.
pub fn own_addresses(net: &Snapshot) -> Vec<String> {
    let v4: Vec<&IpAddr> = net.me.addresses.iter().filter(|a| a.is_ipv4()).collect();
    let shown = if v4.is_empty() { net.me.addresses.iter().collect() } else { v4 };
    let port = net.me.port;
    shown
        .into_iter()
        .map(|&ip| if port == DEFAULT_PORT { ip.to_string() } else { SocketAddr::new(ip, port).to_string() })
        .collect()
}

/// Why `addr` can't be paired with, known without trying.
fn refused(addr: SocketAddr, net: &Snapshot) -> Option<String> {
    let me = &net.me;
    if addr.port() == me.port && (addr.ip().is_loopback() || me.addresses.contains(&addr.ip())) {
        return Some("That's this computer's own address. Type the other computer's.".into());
    }
    let there = net.computers.iter().find(|c| c.addresses.contains(&addr))?;
    there.status.is_paired().then(|| format!("{} is there, and it's already paired with this computer.", there.name))
}

impl Ui {
    /// "Connect": tries the address typed.
    pub fn connect_by_address(&mut self) {
        let Some(net) = &self.net else { return };
        let typed = self.find.address.text.trim().to_owned();
        if typed.is_empty() || matches!(self.find.trying, Trying::Now(_)) {
            return;
        }
        let Some(addr) = parse(&typed) else {
            self.find.trying =
                Trying::Failed("That isn't an address. The other computer shows its own, like 192.168.1.20.".into());
            return;
        };
        if let Some(why) = refused(addr, net) {
            self.find.trying = Trying::Failed(why);
            return;
        }
        self.find.attempt += 1;
        self.find.trying = Trying::Now(typed.clone());
        self.pairing.want_anyone();
        let (attempt, Some(engine)) = (self.find.attempt, self.engine.clone()) else { return };
        let handle = engine.handle();
        engine.ask_apart(move |node| {
            let failed = |why: String| {
                handle.update(move |s: &mut Ui, _| {
                    if s.find.attempt == attempt && s.find.trying != Trying::No {
                        s.find.trying = Trying::Failed(why);
                    }
                });
            };
            // The engine tries an address without saying how it went: ask
            // first whether anything is there at all.
            if let Err(e) = TcpStream::connect_timeout(&addr, ANSWER) {
                log::note(&format!("nothing answers at the address typed: {e}"));
                failed(format!(
                    "Nothing answers at {typed}. Check the address, that Otherdesk is running there, and its firewall."
                ));
                return Ok(());
            }
            node.pair_address(addr);
            std::thread::sleep(PAIRING);
            failed(format!(
                "Something answers at {typed}, but it couldn't be paired with. Check that it's Otherdesk, on the same version as here."
            ));
            Ok(())
        });
    }
}

impl Find {
    /// A computer that wasn't there answered: the try is over.
    pub fn see(&mut self, before: Option<&Snapshot>, now: &Snapshot) {
        let here = |net: &Snapshot, id: DeviceId| {
            net.computers.iter().any(|c| c.id == id && matches!(c.status, Status::Pairing { .. } | Status::Connected))
        };
        let new = now.computers.iter().any(|c| here(now, c.id) && !before.is_some_and(|b| here(b, c.id)));
        if new && self.trying != Trying::No {
            self.trying = Trying::No;
            self.address = TextEdit::new("");
        }
    }
}

/// Nothing has shown up in a while: what to check on the way there.
pub fn causes(p: &Palette) -> El {
    let cause = |i: usize, what: &str, how: &str| {
        row()
            .key(format!("cause{i}"))
            .role("listitem")
            .w_full()
            .gap(8.0)
            .child(text("•").font(ty::CAPTION).color(p.text2).a11y_hidden())
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .child(text(what.to_owned()).w_full().wrap().font(ty::CAPTION).color(p.text))
                    .child(caption(p, how)),
            )
    };
    col()
        .key("causes")
        .role("list")
        .label("Reasons a computer may not show")
        .w_full()
        .px(16.0)
        .py(14.0)
        .gap(10.0)
        .child(title(p, "Can't see a computer? Check that:"))
        .child(cause(0, "Otherdesk is running there", "Open it on that computer: its icon shows in the system tray."))
        .child(cause(
            1,
            "Both are on the same network",
            "Guest Wi-Fi, a VPN or a phone's hotspot keep computers apart.",
        ))
        .child(cause(
            2,
            "No firewall is in the way",
            "Setup lets Otherdesk through Windows Firewall. Another firewall or antivirus may have to be told, on both computers.",
        ))
        .child(cause(3, "Both have the same version", "Update the older one: This computer shows the version."))
}

/// Where to type the other computer's address, with this one's to type there.
pub fn by_address(s: &Ui, p: &Palette, net: &Snapshot) -> El {
    let field = text_input(&s.find.address, ty::BODY)
        .key("find/address")
        .label("Address of the other computer")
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
        .placeholder("192.168.1.20", p.text2)
        .caret(p.accent, p.accent.alpha(0.3))
        .on_edit(|s: &mut Ui| &mut s.find.address)
        .on_submit(|s: &mut Ui, _| s.connect_by_address());
    let mut c = col()
        .key("find/by-address")
        .w_full()
        .px(16.0)
        .py(14.0)
        .gap(8.0)
        .child(title(p, "Connect by address"))
        .child(caption(p, "Type the other computer's address. It shows there under This computer."))
        .child(row().w_full().gap(8.0).center_y().child(field).child(button(
            p,
            "find/connect",
            "Connect",
            Kind::Secondary,
            act(|s, _| s.connect_by_address()),
        )));
    let said = match &s.find.trying {
        Trying::No => None,
        Trying::Now(typed) => Some((format!("Trying {typed}…"), p.text2, "status")),
        Trying::Failed(why) => Some((why.clone(), p.coral, "alert")),
    };
    if let Some((words, color, role)) = said {
        c = c.child(text(words).key("find/said").role(role).w_full().wrap().font(ty::CAPTION).color(color));
    }
    let own = own_addresses(net);
    if !own.is_empty() {
        c = c.child(
            row()
                .key("find/own")
                .w_full()
                .gap(6.0)
                .wrap()
                .child(text("This computer's address:").font(ty::CAPTION).color(p.text2))
                .child(text(own.join(", ")).font(ty::CAPTION).color(p.text).selectable(true)),
        );
    }
    c
}

/// The line that says it's looking, or that it found none so far.
pub fn searching(p: &Palette, looked_long: bool) -> El {
    item(
        "searching",
        Some(el().size(32.0, 32.0).center().child(icon(&icons::WIFI, 18.0).color(p.text3)).a11y_hidden()),
        caption(
            p,
            if looked_long {
                "No other computers found yet. Otherdesk keeps looking."
            } else {
                "Looking for other computers running Otherdesk…"
            },
        ),
        None,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_read_as_people_type_them() {
        let at = |s: &str| parse(s).map(|a| a.to_string());
        assert_eq!(at(" 192.168.1.20 ").as_deref(), Some("192.168.1.20:47480"));
        assert_eq!(at("192.168.1.20:5000").as_deref(), Some("192.168.1.20:5000"));
        assert_eq!(at("2001:db8::8").as_deref(), Some("[2001:db8::8]:47480"));
        assert_eq!(at("[2001:db8::8]").as_deref(), Some("[2001:db8::8]:47480"));
        assert_eq!(at("[2001:db8::8]:5000").as_deref(), Some("[2001:db8::8]:5000"));
        for no in ["", "DESK-B", "192.168.1", "192.168.1.20:", "192.168.1.20:0", "0.0.0.0", "224.0.0.1"] {
            assert_eq!(at(no), None, "{no}");
        }
    }

    #[test]
    fn what_needs_no_trying_is_said_at_once() {
        let mut ui = Ui::new();
        crate::scene_computers(&mut ui);
        let mut say = |typed: &str| {
            ui.find.trying = Trying::No;
            ui.find.address = TextEdit::new(typed);
            ui.connect_by_address();
            ui.find.trying.clone()
        };
        let failed = |t: Trying, words: &str| matches!(t, Trying::Failed(why) if why.contains(words));
        assert!(failed(say("LAPTOP"), "isn't an address"));
        assert!(failed(say("192.168.100.20"), "own address"));
        assert!(failed(say("192.168.100.31"), "LAPTOP"));
        assert_eq!(say(""), Trying::No);
        // One nearby, not paired yet, is tried like any other.
        assert_eq!(say("192.168.100.44"), Trying::Now("192.168.100.44".into()));
    }

    #[test]
    fn an_answer_ends_the_try() {
        let mut ui = Ui::new();
        crate::scene_computers(&mut ui);
        let before = ui.net.clone().unwrap();
        ui.find.trying = Trying::Now("192.168.100.44".into());
        ui.find.see(Some(&before), &before);
        assert_ne!(ui.find.trying, Trying::No);
        crate::scene_pairing_queue(&mut ui);
        let after = ui.net.clone().unwrap();
        ui.find.see(Some(&before), &after);
        assert_eq!(ui.find.trying, Trying::No);
    }
}
