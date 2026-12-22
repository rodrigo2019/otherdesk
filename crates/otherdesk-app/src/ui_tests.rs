//! The window driven as a person would: keys and clicks on sample states.

use otherdesk_core::DeviceId;
use rune::{Env, Key, KeyEvent, Mods, Runtime, TextEdit};

use crate::Ui;
use crate::shell::{self, Page};

type Window = Runtime<Ui>;

fn window(scene: fn(&mut Ui)) -> Window {
    let mut ui = Ui::new();
    ui.sample = true;
    scene(&mut ui);
    let mut window = Runtime::new(ui, shell::view, (940.0, 1400.0), Env::new(false, 1.0));
    window.frame(0.0);
    window
}

fn shows(window: &Window, words: &str) -> bool {
    window.accessibility_json().to_string().contains(words)
}

#[test]
fn a_failed_start_says_why_on_every_page_and_offers_another_try() {
    let mut w = window(crate::scene_couldnt_start);
    for page in ["overview", "this-computer"] {
        w.click(page);
        w.frame(0.0);
        assert!(shows(&w, "Otherdesk couldn't start"), "{page}");
        assert!(shows(&w, "Another copy of Otherdesk is already running"), "{page}");
        assert!(w.find("retry").is_some() && w.find("failed/logs").is_some());
    }
}

#[test]
fn logs_and_diagnostics_are_under_this_computer() {
    let w = window(crate::scene_this_computer);
    assert!(shows(&w, "Open logs") && shows(&w, "Copy diagnostics"));
}

fn press(w: &mut Window, key: Key) {
    w.key(KeyEvent { key, mods: Mods::default() });
    w.frame(0.0);
}

fn click(w: &mut Window, key: &str) {
    w.click(key);
    w.frame(0.0);
}

fn hex(byte: u8) -> String {
    DeviceId([byte; 32]).to_hex()
}

#[test]
fn the_pairing_dialog_holds_the_window_until_it_is_answered() {
    let mut w = window(crate::scene_pairing_queue);
    assert!(shows(&w, "Pair with OFFICE?") && shows(&w, "482 913"));
    assert!(!shows(&w, "107 556"), "one code at a time");
    assert!(shows(&w, "1 more computer wants to pair"));
    // A key pressed as it appears confirms nothing.
    assert_eq!(w.presented_focus_key(), Some("code"));
    // The pages stay behind it.
    let mut ui_page = None;
    w.update(|s, tx| {
        crate::on_key(s, &KeyEvent { key: Key::Command('3'), mods: Mods::default() }, tx);
        ui_page = Some(s.page);
    });
    assert_eq!(ui_page, Some(Page::Overview));
    let _ = w.try_click("clipboard");
    w.frame(0.0);
    assert!(shows(&w, "Pair with OFFICE?"));
    // Escape cancels it, and the one that waited is shown.
    press(&mut w, Key::Escape);
    assert!(shows(&w, "Pair with STUDIO?") && shows(&w, "107 556"));
    press(&mut w, Key::Escape);
    assert!(!shows(&w, "Pair with"));
}

#[test]
fn a_declined_computer_asks_on_a_line_of_its_own() {
    let mut w = window(crate::scene_pairing_declined);
    assert!(!shows(&w, "Pair with STUDIO?"));
    assert!(shows(&w, "You declined it a moment ago"));
    click(&mut w, &format!("pair/show/{}", hex(0x73)));
    assert!(shows(&w, "Pair with STUDIO?"));
}

#[test]
fn an_error_goes_when_dismissed_or_when_the_page_changes() {
    let mut w = window(crate::scene_error);
    assert!(shows(&w, "isn't on the network right now"));
    click(&mut w, "error/dismiss");
    assert!(!shows(&w, "isn't on the network right now"));
    let mut w = window(crate::scene_error);
    click(&mut w, "files");
    click(&mut w, "overview");
    assert!(!shows(&w, "isn't on the network right now"));
}

#[test]
fn unpairing_and_updating_ask_first() {
    let mut w = window(crate::scene_other_versions);
    let (unpair, update) = (format!("unpair/{}", hex(0x62)), format!("update/{}", hex(0x62)));
    click(&mut w, &unpair);
    assert!(shows(&w, "Both computers forget each other"));
    assert_eq!(w.presented_focus_key(), Some("confirm/cancel"));
    press(&mut w, Key::Escape);
    assert!(!shows(&w, "forget each other"));
    assert_eq!(w.presented_focus_key(), Some(unpair.as_str()));
    // A computer that isn't connected can't be told now.
    click(&mut w, &format!("unpair/{}", hex(0x51)));
    assert!(shows(&w, "finds out the next time"));
    click(&mut w, &update);
    assert!(shows(&w, "It can close there") && !shows(&w, "finds out the next time"));
    click(&mut w, "confirm/yes");
    assert!(!shows(&w, "It can close there"));
}

#[test]
fn a_long_search_says_what_to_check_and_takes_an_address() {
    let mut w = window(crate::scene_empty);
    assert!(shows(&w, "Looking for other computers") && !shows(&w, "firewall"));
    w.update(|s, _| s.find.looked_long = true);
    w.frame(0.0);
    for words in ["Otherdesk is running there", "same network", "firewall", "same version", "192.168.100.20"] {
        assert!(shows(&w, words), "{words}");
    }
    w.update(|s, _| s.find.address = TextEdit::new("DESK-B"));
    click(&mut w, "find/connect");
    assert!(shows(&w, "That isn't an address"));
    // With others around it stays folded.
    let mut w = window(crate::scene_computers);
    w.update(|s, _| s.find.looked_long = true);
    w.frame(0.0);
    assert!(!shows(&w, "firewall"));
    click(&mut w, "find/help");
    assert!(shows(&w, "firewall") && w.find("find/address").is_some());
}

#[test]
fn a_computer_that_cannot_be_paired_with_says_why() {
    let w = window(crate::scene_pairing_failed);
    assert!(shows(&w, "Couldn't pair: it didn't answer."));
    assert!(shows(&w, "It runs an older Otherdesk: update that computer."));
    assert!(w.find(&format!("pair/{}", hex(0x73))).is_some());
    assert!(w.find(&format!("pair/{}", hex(0x84))).is_none(), "pairing can't work until it's updated");
}

#[test]
fn choosing_a_relay_of_ones_own_changes_nothing_until_it_is_used() {
    let mut w = window(crate::scene_this_computer);
    let choose = |w: &mut Window| w.update(|s, _| s.own_relay = true);
    choose(&mut w);
    w.frame(0.0);
    assert!(shows(&w, "the public servers stay in use"));
    assert!(w.find("internet/use").is_none(), "nothing typed yet");
    w.update(|s, _| s.relay = TextEdit::new("relay.example.com"));
    w.frame(0.0);
    assert!(w.find("internet/use").is_some());
    let mut setting = None;
    w.update(|s, _| setting = s.net.as_ref().unwrap().settings.internet.clone());
    assert_eq!(setting.as_deref(), Some(otherdesk_core::N0_SERVERS));
    // Leaving without using it leaves the choice as it was.
    click(&mut w, "files");
    click(&mut w, "this-computer");
    assert!(!shows(&w, "stay in use"));
}

#[test]
fn a_pause_shows_on_every_page_and_holds_the_switches() {
    let mut w = window(crate::scene_paused);
    for page in ["overview", "screen", "clipboard", "files", "this-computer"] {
        click(&mut w, page);
        assert!(shows(&w, "Screen and file sharing is paused."), "{page}");
        // Text and images can't be paused, and it says so.
        assert!(shows(&w, "Copied text and images still go to connected computers."), "{page}");
        assert!(w.find("paused/resume").is_some());
    }
    for (page, switch) in [("screen", "screen/share"), ("clipboard", "files"), ("files", "drives/share")] {
        click(&mut w, page);
        assert!(shows(&w, "It turns on again when you resume"), "{page}: {switch}");
    }
}

#[test]
fn a_row_of_choices_is_one_tab_stop() {
    let mut w = window(crate::scene_this_computer);
    w.update(|_, tx| tx.focus("internet/via", true));
    w.frame(0.0);
    let first = w.presented_focus_key().map(str::to_owned);
    assert!(first.as_deref().is_some_and(|k| k.starts_with("seg")), "{first:?}");
    press(&mut w, Key::Right);
    let second = w.presented_focus_key().map(str::to_owned);
    assert!(second != first && second.as_deref().is_some_and(|k| k.starts_with("seg")), "{second:?}");
    press(&mut w, Key::Tab);
    let after = w.presented_focus_key().map(str::to_owned);
    assert!(!after.as_deref().is_some_and(|k| k.starts_with("seg")), "{after:?}");
}

#[test]
fn what_is_shared_never_shows_as_paused() {
    let mut w = window(crate::scene_paused);
    assert!(shows(&w, "Screen and file sharing is paused."));
    // The pause is still remembered, but something is shared.
    w.update(|s, _| s.net.as_mut().unwrap().settings.share_screen = true);
    w.frame(0.0);
    assert!(!shows(&w, "sharing is paused"));
    click(&mut w, "screen");
    assert!(!shows(&w, "It turns on again when you resume"));
}
