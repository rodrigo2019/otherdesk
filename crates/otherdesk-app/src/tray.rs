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

/// What the icon says at a glance, as a dot on its corner. The tooltip says
/// it in words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    None,
    /// Otherdesk couldn't start.
    Trouble,
}

impl Badge {
    fn color(self) -> Option<[u8; 3]> {
        match self {
            Badge::None => None,
            Badge::Trouble => Some([0xE0, 0x4F, 0x3D]),
        }
    }

    fn words(self) -> &'static str {
        match self {
            Badge::None => "Otherdesk",
            Badge::Trouble => "Otherdesk couldn't start",
        }
    }
}

/// Puts the icon in the tray, unless it's there.
pub fn show(handle: AppHandle<Ui>) -> Result<(), TrayError> {
    let mut slot = slot();
    if slot.is_some() {
        return Ok(());
    }
    let spec = TraySpec::new("io.github.otherdesk", "Otherdesk", icon(Badge::None)?)
        .tooltip(Badge::None.words())
        .menu(vec![TrayItem::action("open", "Open Otherdesk"), TrayItem::Separator, TrayItem::action("quit", "Quit")]);
    *slot = Some(Tray::new(spec, move |event| match event {
        TrayEvent::Activate { token: Some(token) } => handle.activate(token),
        TrayEvent::Activate { token: None } => handle.open(),
        TrayEvent::Menu(id) if id == "open" => handle.open(),
        TrayEvent::Menu(id) if id == "quit" => handle.quit(),
        _ => {}
    })?);
    Ok(())
}

pub fn badge(badge: Badge) {
    let slot = slot();
    let Some(tray) = slot.as_ref() else { return };
    tray.set_tooltip(badge.words());
    if let Err(e) = icon(badge).and_then(|icon| tray.set_icon(icon)) {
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
}
