//! "Copy diagnostics": what someone helping needs to know, as text the
//! person can read before sending it.
//!
//! It leaves out what says where computers are and whose they are: names,
//! addresses, relays, ids and the person's folder.

use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};

use otherdesk_core::{Computer, InternetStatus, Link, N0_SERVERS, Snapshot, Status};

use crate::{Ui, log};

/// How many of the log's last lines go along.
const LINES: usize = 200;

pub fn report(s: &Ui) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Otherdesk {} (protocol {}), {} {}",
        otherdesk_core::VERSION,
        otherdesk_core::PROTOCOL_VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    if let Some(why) = &s.failed {
        let _ = writeln!(out, "Couldn't start: {why}");
    }
    if let Some(service) = s.service {
        let _ = writeln!(out, "Service: {service:?}");
    }
    if let Some(net) = &s.net {
        about(&mut out, net);
    }
    if let Some(error) = &s.error {
        let _ = writeln!(out, "Shown in the window: {error}");
    }
    let _ = write!(out, "\nLog:\n{}\n", log::tail(LINES));
    conceal(&out, &hidden(s))
}

fn about(out: &mut String, net: &Snapshot) {
    let on = |on: bool| if on { "on" } else { "off" };
    let set = &net.settings;
    let internet = match set.internet.as_deref() {
        None => "off",
        Some(N0_SERVERS) => "public servers",
        Some(_) => "own relay",
    };
    let state = match &net.me.internet {
        InternetStatus::Off => "off".to_owned(),
        InternetStatus::Connecting => "connecting".to_owned(),
        InternetStatus::Online => "connected".to_owned(),
        InternetStatus::Failed(why) | InternetStatus::Unreachable(why) => format!("not working: {why}"),
    };
    let _ = writeln!(
        out,
        "Sharing: screen {}, sound {}, copied files {}, drives {}; clipboard {}",
        on(set.share_screen),
        on(set.share_sound),
        on(set.share_files),
        on(set.share_drives),
        if net.me.clipboard { "available" } else { "not available" }
    );
    let _ = writeln!(out, "Internet: {internet} ({state})");
    let _ = writeln!(
        out,
        "Listening on port {}, {} IPv4 and {} IPv6 addresses",
        net.me.port,
        net.me.addresses.iter().filter(|a| a.is_ipv4()).count(),
        net.me.addresses.iter().filter(|a| a.is_ipv6()).count()
    );
    let _ = writeln!(out, "Virtual desktops: {}, can make them: {}", net.desktops.len(), net.can_make_desktops);
    for c in &net.computers {
        let _ = writeln!(out, "- {}: {}", c.name, computer(c));
    }
}

fn computer(c: &Computer) -> String {
    let mut words = match c.status {
        Status::Found => "seen on the network",
        Status::Connecting => "connecting",
        Status::Pairing { .. } => "pairing",
        Status::Paired => "paired, not connected",
        Status::Connected => "connected",
    }
    .to_owned();
    if let Some(link) = c.link {
        words.push_str(match link {
            Link::Local => " on the local network",
            Link::Ipv6 => " over the internet, IPv6",
            Link::Ipv4 => " over the internet, IPv4",
            Link::Relay => " through the relay",
        });
    }
    if let Some(v) = &c.version {
        let _ =
            write!(words, ", Otherdesk {} (protocol {})", v.app.as_deref().unwrap_or("of unknown version"), v.protocol);
    }
    if let Some(l) = &c.latency {
        let _ = write!(words, ", {} there and back", otherdesk_core::millis(l.round_trip));
    }
    if let Some(s) = &c.streaming {
        let _ = write!(words, ", showing its screen: {s:?}");
    }
    words
}

/// Words to take out of the report, and what stands in for each.
fn hidden(s: &Ui) -> Vec<(String, String)> {
    let mut hidden = Vec::new();
    if let Some(net) = &s.net {
        hidden.push((net.me.name.clone(), "[this computer]".into()));
        for (i, c) in net.computers.iter().enumerate() {
            hidden.push((c.name.clone(), format!("[computer {}]", i + 1)));
        }
        if let Some(relay) = net.settings.internet.as_deref().filter(|r| *r != N0_SERVERS) {
            hidden.push((crate::relay_as_typed(relay).to_owned(), "[relay]".into()));
        }
    }
    let typed = crate::relay_as_typed(&s.relay.text);
    hidden.push((typed.to_owned(), "[relay]".into()));
    // Computers that were in the window before, and aren't now.
    for (name, stand_in) in log::names() {
        if !hidden.iter().any(|(word, _)| *word == name) {
            hidden.push((name, stand_in));
        }
    }
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(folder) = std::env::var(var) {
            hidden.push((folder, "[home]".into()));
        }
    }
    // The longest first, so that "PC-2" isn't read as "PC" and "-2".
    hidden.retain(|(word, _)| !word.trim().is_empty());
    hidden.sort_by_key(|(word, _)| std::cmp::Reverse(word.len()));
    hidden
}

fn conceal(text: &str, hidden: &[(String, String)]) -> String {
    addresses_out(&words_out(text, hidden))
}

/// `text` with what stands in for each hidden word, which come longest
/// first.
pub fn words_out(text: &str, hidden: &[(String, String)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut before: Option<char> = None;
    // Words first, as wholes: a computer called "on" mustn't take "on" out
    // of the middle of "connected".
    'text: while let Some(c) = rest.chars().next() {
        if !before.is_some_and(char::is_alphanumeric) {
            for (word, stand_in) in hidden {
                if let Some(after) = strip_word(rest, word) {
                    out.push_str(stand_in);
                    before = Some(']');
                    rest = after;
                    continue 'text;
                }
            }
        }
        out.push(c);
        before = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// `text` after `word`, in any case, when it starts with that whole word.
fn strip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let start = text.get(..word.len())?;
    let after = &text[word.len()..];
    (start.eq_ignore_ascii_case(word) && !after.chars().next().is_some_and(char::is_alphanumeric)).then_some(after)
}

/// Takes out IP and hardware addresses, links and ids, whoever's they are.
fn addresses_out(text: &str) -> String {
    let part = |c: char| c.is_ascii_alphanumeric() || ".:-_/%[]".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find(|c| !part(c)).unwrap_or(rest.len());
        let (token, after) = rest.split_at(end);
        let core = token.trim_end_matches(['.', ':', '-', '/']);
        match address(core) {
            Some(stand_in) => {
                out.push_str(stand_in);
                out.push_str(&token[core.len()..]);
            }
            None => out.push_str(token),
        }
        let next = after.find(part).unwrap_or(after.len());
        out.push_str(&after[..next]);
        rest = &after[next..];
    }
    out
}

fn address(token: &str) -> Option<&'static str> {
    if token.contains("://") {
        // Where Otherdesk itself comes from says nothing about anyone.
        return (!token.starts_with("https://github.com/")).then_some("[link]");
    }
    let bare = token.trim_start_matches('[').trim_end_matches(']');
    let bare = bare.split('%').next().unwrap_or(bare);
    let ip = token.parse::<SocketAddr>().map(|a| a.ip()).or_else(|_| bare.parse::<IpAddr>());
    if let Ok(ip) = ip {
        return (!ip.is_loopback() && !ip.is_unspecified()).then_some("[address]");
    }
    // `[fe80::1%12]:47480`.
    if token.starts_with('[') && bare.trim_end_matches(']').parse::<IpAddr>().is_ok() {
        return Some("[address]");
    }
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    let hardware = |by: char| token.split(by).count() == 6 && token.split(by).all(|pair| pair.len() == 2 && hex(pair));
    if hardware(':') || hardware('-') {
        return Some("[address]");
    }
    if token.len() >= 16 && hex(token) {
        return Some("[id]");
    }
    let host = token.to_ascii_lowercase();
    (host.ends_with(".local") || host.ends_with(".lan")).then_some("[address]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_computer_can_be_found_from_what_is_copied() {
        let mut ui = Ui::new();
        crate::scene_internet_relay(&mut ui);
        ui.error = Some("can't reach 192.168.100.31:47480: timed out (OFFICE, relay.example.com)".into());
        let report = report(&ui);
        for secret in ["192.168", "2001:db8", "LAPTOP", "MEDIA-PC", "OFFICE", "DESK-A", "example.org", "example.com"] {
            assert!(!report.contains(secret), "{secret} is in:\n{report}");
        }
        assert!(report.contains(otherdesk_core::VERSION));
        assert!(report.contains("Internet: own relay (not working: can't reach [relay])"), "{report}");
        assert!(report.contains("[computer 1]: connected on the local network"), "{report}");
    }

    #[test]
    fn addresses_go_and_everything_else_stays() {
        for (from, to) in [
            ("can't dial 10.0.0.7:47480: refused", "can't dial [address]: refused"),
            ("from 10.0.0.7.", "from [address]."),
            ("V6([2001:db8::1]:47480)", "V6([address])"),
            ("at fe80::1%12, port 9", "at [address], port 9"),
            ("at [fe80::1%12]:47480", "at [address]"),
            ("woke 0a:1b:2c:3d:4e:5f and 0A-1B-2C-3D-4E-5F", "woke [address] and [address]"),
            ("via https://relay.example.org/", "via [link]/"),
            ("found DESK-B.local.", "found [address]."),
            ("node 9f86d081884c7d659a2feaa0c55ad015", "node [id]"),
            // Not addresses.
            ("2026-12-21T19:53:02Z Otherdesk 0.6.2 started", "2026-12-21T19:53:02Z Otherdesk 0.6.2 started"),
            ("listening on 127.0.0.1:5000", "listening on 127.0.0.1:5000"),
            (
                "panic in main at crates/otherdesk-app/src/main.rs:12:5: oh",
                "panic in main at crates/otherdesk-app/src/main.rs:12:5: oh",
            ),
        ] {
            assert_eq!(addresses_out(from), to);
        }
    }

    #[test]
    fn names_go_only_as_whole_words() {
        let hidden = [("on-2".to_owned(), "[b]".to_owned()), ("on".to_owned(), "[a]".to_owned())];
        assert_eq!(conceal("connected to ON-2 and on, not one", &hidden), "connected to [b] and [a], not one");
        assert_eq!(conceal("ação on", &hidden), "ação [a]");
    }
}
