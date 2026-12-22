//! Colours and type for the window, light and dark.
//!
//! Warm, quiet neutrals carry everything. Colour is kept for what it means:
//! purple for what you choose and do, periwinkle for the other computer
//! (connected, on a desktop of its own), amber only while someone else is
//! looking at this screen or has its files open, coral for what went wrong.

use rune::{Color, Family, TextStyle};

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// Behind the sidebar and the titlebar, where Mica shows when Windows draws it.
    pub window: Color,
    /// The page: an opaque sheet set into the window.
    pub sheet: Color,
    pub sheet_edge: Color,
    /// Groups of rows on the page.
    pub group: Color,
    pub group_border: Color,
    pub text: Color,
    pub text2: Color,
    /// The quietest words, still readable: 4.5:1 or more on every surface.
    pub text3: Color,
    pub hair: Color,
    pub hover: Color,
    pub press: Color,
    /// The sidebar's selected page.
    pub selection: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub peer: Color,
    pub peer_text: Color,
    pub amber: Color,
    pub coral: Color,
    pub track: Color,
    pub thumb: Color,
    pub switch_off: Color,
    pub knob: Color,
    pub shadow: Color,
    pub edge: Color,
    pub desk: Color,
    pub desk_border: Color,
    pub secondary: Color,
    pub secondary_border: Color,
}

/// `0xRRGGBB` in sRGB, as a designer writes it.
fn rgb(hex: u32) -> Color {
    rgba(hex, 1.0)
}

fn rgba(hex: u32, a: f32) -> Color {
    let decode = |byte: u32| {
        let x = (byte & 0xff) as f32 / 255.0;
        if x <= 0.040_45 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) }
    };
    Color { r: decode(hex >> 16), g: decode(hex >> 8), b: decode(hex), a }
}

impl Palette {
    pub fn new(dark: bool) -> Palette {
        if dark {
            Palette {
                dark,
                window: rgb(0x1B1A1E),
                sheet: rgb(0x232227),
                sheet_edge: rgba(0xFFFFFF, 0.06),
                group: rgb(0x2A292F),
                group_border: rgba(0xFFFFFF, 0.055),
                text: rgb(0xEDECF0),
                text2: rgb(0xA7A5AF),
                text3: rgb(0x93919B),
                hair: rgba(0xFFFFFF, 0.07),
                hover: rgba(0xFFFFFF, 0.045),
                press: rgba(0xFFFFFF, 0.08),
                selection: rgba(0xFFFFFF, 0.075),
                accent: rgb(0x7B68EE),
                on_accent: Color::WHITE,
                peer: rgb(0x9AA8FA),
                peer_text: rgb(0xB9C2FC),
                amber: rgb(0xE6B46F),
                coral: rgb(0xF28B7D),
                track: rgba(0xFFFFFF, 0.06),
                thumb: rgb(0x403F47),
                switch_off: rgba(0xFFFFFF, 0.16),
                knob: Color::WHITE,
                shadow: rgba(0x000000, 0.35),
                edge: rgba(0x000000, 0.3),
                desk: rgba(0xFFFFFF, 0.045),
                desk_border: rgba(0xFFFFFF, 0.08),
                secondary: rgba(0xFFFFFF, 0.06),
                secondary_border: rgba(0xFFFFFF, 0.07),
            }
        } else {
            Palette {
                dark,
                window: rgb(0xEEEDEB),
                sheet: rgb(0xF9F9F8),
                sheet_edge: rgba(0x000000, 0.06),
                group: rgb(0xFFFFFF),
                group_border: rgba(0x000000, 0.07),
                text: rgb(0x1B1A1F),
                text2: rgb(0x5D5A65),
                text3: rgb(0x6B6873),
                hair: rgba(0x000000, 0.065),
                hover: rgba(0x000000, 0.04),
                press: rgba(0x000000, 0.07),
                selection: rgba(0x000000, 0.06),
                accent: rgb(0x6449DB),
                on_accent: Color::WHITE,
                peer: rgb(0x7385F2),
                peer_text: rgb(0x4655C8),
                amber: rgb(0xA4630F),
                coral: rgb(0xC4473A),
                track: rgba(0x000000, 0.055),
                thumb: Color::WHITE,
                switch_off: rgba(0x000000, 0.18),
                knob: Color::WHITE,
                shadow: rgba(0x000000, 0.12),
                edge: rgba(0x000000, 0.14),
                desk: rgb(0xF2F1EF),
                desk_border: rgba(0x000000, 0.08),
                secondary: Color::WHITE,
                secondary_border: rgba(0x000000, 0.11),
            }
        }
    }
}

/// Text styles. Segoe UI Variable is Windows 11's own face; Inter stands in
/// where it's missing.
pub mod ty {
    use super::*;

    pub const FAMILIES: (&str, &str) = ("\"Segoe UI Variable Text\", \"Segoe UI\", Inter", "ui-monospace");
    const DISPLAY: Family = Family::Named("\"Segoe UI Variable Display\", \"Segoe UI\", Inter");

    pub const TITLE: TextStyle = TextStyle::new(24.0, 600.0).family(DISPLAY).tracking(-0.2);
    pub const PROMPT: TextStyle = TextStyle::new(22.0, 600.0).family(DISPLAY).tracking(-0.2);
    pub const HEADING: TextStyle = TextStyle::new(14.0, 600.0).family(DISPLAY);
    pub const BODY: TextStyle = TextStyle::new(13.0, 400.0).lh(19.0);
    pub const NAV: TextStyle = TextStyle::new(13.0, 400.0);
    pub const STRONG: TextStyle = TextStyle::new(13.0, 600.0);
    pub const BUTTON: TextStyle = TextStyle::new(13.0, 500.0);
    pub const CAPTION: TextStyle = TextStyle::new(12.0, 400.0).lh(17.0);
    pub const SMALL: TextStyle = TextStyle::new(12.0, 500.0);
    pub const APP: TextStyle = TextStyle::new(12.0, 400.0);
    pub const CODE: TextStyle = TextStyle::new(44.0, 600.0).family(DISPLAY).features("'tnum' 1").tracking(1.5);
    pub const MONO: TextStyle = TextStyle::new(12.5, 400.0).family(Family::SystemMono);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG contrast. `Color` is linear, as luminance needs it.
    fn contrast(a: Color, b: Color) -> f32 {
        let light = |c: Color| 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b + 0.05;
        let (a, b) = (light(a), light(b));
        a.max(b) / a.min(b)
    }

    #[test]
    fn words_can_be_read_on_every_surface() {
        assert!((contrast(Color::WHITE, Color::BLACK) - 21.0).abs() < 0.01);
        for dark in [false, true] {
            let p = Palette::new(dark);
            for (surface, on) in [("window", p.window), ("sheet", p.sheet), ("group", p.group)] {
                for (name, ink) in [("text", p.text), ("text2", p.text2), ("text3", p.text3)] {
                    let ratio = contrast(ink, on);
                    assert!(ratio >= 4.5, "{name} on {surface}, dark {dark}: {ratio:.2}");
                }
            }
        }
    }
}
