//! The icon in the system tray.

use std::sync::{Mutex, MutexGuard};

use rune::{AppHandle, Tray, TrayError, TrayEvent, TrayIcon, TrayItem, TraySpec};

use crate::{Ui, log};

/// The logo at every size a tray asks for: 16 to 32 px for Windows at 100 to
/// 200 % scaling, 22 and 44 px for the macOS menu bar. Drawn by
/// `assets/brand/generate.py`.
const PNGS: [&[u8]; 6] = [
    include_bytes!("../../../assets/brand/png/otherdesk-16.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-20.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-22.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-24.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-32.png"),
    include_bytes!("../../../assets/brand/png/otherdesk-44.png"),
];

/// The one icon: it stays until the app quits.
static TRAY: Mutex<Option<Tray>> = Mutex::new(None);

fn slot() -> MutexGuard<'static, Option<Tray>> {
    TRAY.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the icon, its tooltip and its menu say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// Otherdesk runs: there is something to pause.
    pub running: bool,
    pub failed: bool,
    pub paused: bool,
    /// Who sees this screen now.
    pub watched_by: Vec<String>,
    /// Who has this computer's files open now.
    pub browsed_by: Vec<String>,
}

/// What the icon says at a glance, as a dot on its corner. The tooltip says
/// it in words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Badge {
    None,
    /// Otherdesk couldn't start.
    Trouble,
    /// Someone sees this screen or has this computer's files open.
    InUse,
    Paused,
}

impl Badge {
    fn color(self) -> Option<[u8; 3]> {
        match self {
            Badge::None => None,
            Badge::Trouble => Some([0xE0, 0x4F, 0x3D]),
            Badge::InUse => Some([0xF0, 0xA0, 0x30]),
            Badge::Paused => Some([0x8E, 0x8C, 0x96]),
        }
    }
}

/// "LAPTOP", "LAPTOP and STUDIO", "3 computers": a tooltip is short.
fn who(names: &[String]) -> String {
    match names {
        [one] => one.chars().take(30).collect(),
        [one, two] if one.len() + two.len() <= 40 => format!("{one} and {two}"),
        _ => format!("{} computers", names.len()),
    }
}

impl State {
    fn badge(&self) -> Badge {
        if self.failed {
            Badge::Trouble
        } else if !self.watched_by.is_empty() || !self.browsed_by.is_empty() {
            Badge::InUse
        } else if self.paused {
            Badge::Paused
        } else {
            Badge::None
        }
    }

    /// Who is using this computer, a line each.
    fn in_use(&self) -> Vec<String> {
        let verb =
            |names: &[String], one: &str, many: &str| if names.len() == 1 { one.to_owned() } else { many.to_owned() };
        let mut lines = Vec::new();
        if !self.watched_by.is_empty() {
            lines.push(format!("{} {} this screen", who(&self.watched_by), verb(&self.watched_by, "sees", "see")));
        }
        if !self.browsed_by.is_empty() {
            let verb = verb(&self.browsed_by, "has", "have");
            lines.push(format!("{} {verb} this computer's files open", who(&self.browsed_by)));
        }
        lines
    }

    fn tooltip(&self) -> String {
        if self.failed {
            return "Otherdesk couldn't start".into();
        }
        let mut lines =
            vec![if self.paused { "Otherdesk, screen and file sharing paused" } else { "Otherdesk" }.to_owned()];
        lines.extend(self.in_use());
        lines.join("\n")
    }

    fn menu(&self) -> Vec<TrayItem> {
        let mut menu: Vec<TrayItem> = self
            .in_use()
            .into_iter()
            .enumerate()
            .map(|(i, line)| TrayItem::action(format!("in-use-{i}"), line).enabled(false))
            .collect();
        if !menu.is_empty() {
            menu.push(TrayItem::Separator);
        }
        menu.push(TrayItem::action("open", "Open Otherdesk"));
        let share = if self.paused {
            TrayItem::action("resume", "Resume screen and file sharing")
        } else {
            TrayItem::action("pause", "Pause screen and file sharing")
        };
        menu.push(share.enabled(self.running));
        menu.extend([TrayItem::Separator, TrayItem::action("quit", "Quit")]);
        menu
    }
}

/// Puts the icon in the tray, unless it's there.
pub fn show(handle: AppHandle<Ui>) -> Result<(), TrayError> {
    let mut slot = slot();
    if slot.is_some() {
        return Ok(());
    }
    let state = State::default();
    let spec = TraySpec::new("io.github.otherdesk", "Otherdesk", icon(state.badge())?)
        .tooltip(state.tooltip())
        .menu(state.menu());
    *slot = Some(Tray::new(spec, move |event| match event {
        TrayEvent::Activate { token: Some(token) } => handle.activate(token),
        TrayEvent::Activate { token: None } => handle.open(),
        TrayEvent::Menu(id) if id == "open" => handle.open(),
        TrayEvent::Menu(id) if id == "quit" => handle.quit(),
        TrayEvent::Menu(id) if id == "pause" || id == "resume" => {
            if let Some(engine) = crate::ENGINE.get() {
                engine.pause(id == "pause");
            }
        }
        _ => {}
    })?);
    Ok(())
}

pub fn update(state: &State) {
    let slot = slot();
    let Some(tray) = slot.as_ref() else { return };
    tray.set_tooltip(state.tooltip());
    tray.set_menu(state.menu());
    if let Err(e) = icon(state.badge()).and_then(|icon| tray.set_icon(icon)) {
        log::note(&format!("can't change the tray icon: {e}"));
    }
}

fn icon(badge: Badge) -> Result<TrayIcon, TrayError> {
    let mut whole: Option<TrayIcon> = None;
    for png in PNGS {
        let one = match badge.color().zip(crate::decode_png(png)) {
            Some((color, (w, h, mut rgba))) => {
                dot(&mut rgba, w, h, color);
                TrayIcon::rgba(w, h, rgba)
            }
            None => TrayIcon::from_png(png)?,
        };
        whole = Some(match whole {
            Some(icon) => icon.with_representation(one),
            None => one,
        });
    }
    let icon = whole.expect("there are drawings of the logo");
    // A template icon lets macOS tint it for light and dark menu bars; a
    // dot's colour would be lost.
    Ok(icon.template(badge == Badge::None))
}

/// Draws a dot in the bottom right corner, with a clear ring around it so it
/// reads on the logo.
fn dot(rgba: &mut [u8], w: u32, h: u32, color: [u8; 3]) {
    let r = w as f32 * 0.24;
    let (cx, cy) = (w as f32 - r - 0.5, h as f32 - r - 0.5);
    let ring = (w as f32 * 0.07).max(1.0);
    for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = ((i as u32 % w) as f32 + 0.5, (i as u32 / w) as f32 + 0.5);
        let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
        let clear = (r + ring - d + 0.5).clamp(0.0, 1.0);
        let inside = (r - d + 0.5).clamp(0.0, 1.0);
        let kept = f32::from(px[3]) * (1.0 - clear);
        if inside > 0.0 {
            *px = [color[0], color[1], color[2], (inside * 255.0).max(kept) as u8];
        } else {
            px[3] = kept as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dot_is_in_its_corner_at_every_size() {
        for png in PNGS {
            let (w, h, plain) = crate::decode_png(png).unwrap();
            let mut rgba = plain.clone();
            dot(&mut rgba, w, h, [224, 79, 61]);
            let at = |x: u32, y: u32| (y * w + x) as usize * 4;
            let r = (w as f32 * 0.24) as u32;
            let middle = at(w - r - 1, h - r - 1);
            assert_eq!(rgba[middle..middle + 4], [224, 79, 61, 255]);
            // The other corner keeps the logo.
            let left = at(w / 4, h / 4);
            assert_eq!(rgba[left..left + 4], plain[left..left + 4]);
        }
        assert!(icon(Badge::None).is_ok() && icon(Badge::Trouble).is_ok());
    }

    #[test]
    fn the_tray_says_who_is_using_this_computer() {
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let mut state = State { running: true, ..State::default() };
        assert_eq!((state.badge(), state.tooltip().as_str()), (Badge::None, "Otherdesk"));
        state.paused = true;
        assert_eq!(state.badge(), Badge::Paused);
        assert!(state.tooltip().contains("paused"));
        // Someone still looking matters more than the pause.
        state.watched_by = names(&["LAPTOP"]);
        state.browsed_by = names(&["LAPTOP", "STUDIO", "OFFICE"]);
        assert_eq!(state.badge(), Badge::InUse);
        assert!(state.tooltip().ends_with("LAPTOP sees this screen\n3 computers have this computer's files open"));
        assert!(state.tooltip().encode_utf16().count() < 128, "Windows cuts it there");
        state.watched_by = names(&["LAPTOP", "STUDIO"]);
        assert_eq!(state.in_use()[0], "LAPTOP and STUDIO see this screen");
        state.failed = true;
        assert_eq!(state.badge(), Badge::Trouble);
    }

    #[test]
    fn pausing_is_offered_only_while_there_is_something_to_pause() {
        let labels = |s: &State| {
            s.menu()
                .iter()
                .filter_map(|i| match i {
                    TrayItem::Action { label, enabled, .. } => Some((label.clone(), *enabled)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let pause = "Pause screen and file sharing".to_owned();
        assert!(labels(&State::default()).contains(&(pause.clone(), false)));
        let mut state = State { running: true, ..State::default() };
        assert!(labels(&state).contains(&(pause, true)));
        state.paused = true;
        assert!(labels(&state).contains(&("Resume screen and file sharing".to_owned(), true)));
    }
}
