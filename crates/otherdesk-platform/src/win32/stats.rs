//! The connection's stats kept on the screen, when the person asks for
//! them (the notch's Stats button, or the setting): a small pill of dark
//! glass in the top right corner of a viewer window, over the picture,
//! with a signal meter and the connection's numbers (its delay, Mbit/s
//! and pictures a second). It is drawn the notch's way, into a window with
//! per-pixel alpha that lets the pointer through, and it fades almost
//! away while the pointer is near, so what is under it can still be seen
//! and clicked.
//!
//! The window lives on the viewer's thread; its state is kept in a
//! thread-local, as the notch's is.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, GdiFlush};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, GetWindowRect, HTTRANSPARENT, KillTimer, MA_NOACTIVATE,
    RegisterClassW, SW_HIDE, SW_SHOWNA, SetTimer, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WM_MOUSEACTIVATE,
    WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::notch::{BARS, Canvas, INK, PANEL, Shape, Surface, Text, WHITE, animations_on, render_text, ui_face};
use crate::Result;
use crate::clipboard::os_error;
use crate::screen::Signal;

const CLASS: PCWSTR = w!("OtherdeskViewerStats");

/// Feels for the pointer coming near, and fades.
const TIMER_NEAR: usize = 1;
const SENSE_EVERY: Duration = Duration::from_millis(50);
/// How long it takes to fade away or back.
const FADE: Duration = Duration::from_millis(160);

// Sizes in pixels at 100%, scaled by the window's DPI.
/// How far in from the window's top right corner.
const INSET_TOP: f32 = 10.0;
const INSET_RIGHT: f32 = 12.0;
/// The pill: its height, and the room inside it, left and right.
const PILL_H: f32 = 24.0;
const PAD_X: f32 = 10.0;
/// The signal meter: its bars, their width and the room between them,
/// and the room after it.
const BAR_W: f32 = 3.0;
const BAR_GAP: f32 = 2.0;
const BARS_H: f32 = 10.0;
const METER_GAP: f32 = 7.0;
const TEXT_PX: f32 = 11.5;
/// How near the pointer comes before it fades.
const NEAR: f32 = 24.0;

/// How much of the glass and its edge cover the picture.
const FILL: f32 = 0.62;
const EDGE: f32 = 0.14;
/// How much of it still shows while the pointer is near.
const FADED: f32 = 0.12;

thread_local! {
    static STATS: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// The stats of the viewer window on this thread.
pub(crate) struct Stats {
    hwnd: HWND,
}

impl Stats {
    /// Makes the stats for `owner`, hidden until they are asked for and
    /// there is a connection to show.
    pub fn create(owner: HWND, instance: HMODULE) -> Result<Self> {
        let fail = |e: windows::core::Error| os_error("opening a window", e);
        // SAFETY: plain window creation on this thread, which runs its
        // message loop.
        let hwnd = unsafe {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(stats_proc),
                hInstance: instance.into(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            // Fails harmlessly when another viewer registered it already.
            RegisterClassW(&wc);
            // Owned by the viewer, so it stays above it and on its
            // desktop; the pointer goes through it, and it never takes the
            // keyboard.
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                CLASS,
                None,
                WS_POPUP,
                0,
                0,
                1,
                1,
                Some(owner),
                None,
                Some(instance.into()),
                None,
            )
            .map_err(fail)?
        };
        STATS.with(|s| *s.borrow_mut() = Some(State::new(hwnd, owner)));
        Ok(Stats { hwnd })
    }

    /// How the connection is doing; `None` hides the stats.
    pub fn set_signal(&self, signal: Option<Signal>) {
        with(|s| s.set_signal(signal));
    }

    /// Whether the person wants the stats on the screen.
    pub fn set_pinned(&self, pinned: bool) {
        with(|s| s.set_pinned(pinned));
    }

    /// Follows the viewer window after it moved, changed size or scale.
    pub fn place(&self) {
        with(State::update);
    }
}

impl Drop for Stats {
    fn drop(&mut self) {
        let _ = self.hwnd;
        STATS.with(|s| s.borrow_mut().take());
    }
}

fn with(f: impl FnOnce(&mut State)) {
    STATS.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut()
            && let Some(s) = s.as_mut()
        {
            f(s);
        }
    });
}

extern "system" fn stats_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // The pointer goes through to the picture.
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wparam.0 == TIMER_NEAR => {
            with(|s| {
                if s.hwnd == hwnd {
                    s.sense();
                }
            });
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default handling for everything else.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Where everything goes in the pill, in pixels at `scale`, for numbers
/// `text_w` wide: the pill's size and where the numbers start.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    width: i32,
    height: i32,
    text_x: f32,
}

impl Layout {
    fn new(text_w: f32, scale: f32) -> Layout {
        let pad = (PAD_X * scale).round();
        let text_x = pad + meter_width(scale) + (METER_GAP * scale).round();
        let width = (text_x + text_w + pad).ceil() as i32;
        Layout { width, height: (PILL_H * scale).round() as i32, text_x }
    }
}

/// How wide the signal meter is, in pixels at `scale`.
fn meter_width(scale: f32) -> f32 {
    let n = f32::from(BARS);
    ((BAR_W * n + BAR_GAP * (n - 1.0)) * scale).round()
}

/// Paints the pill into `px` (premultiplied BGRA, `layout`'s size): the
/// glass, `bars` of the meter lit, then `text`.
fn paint(px: &mut [u8], layout: Layout, scale: f32, bars: u8, text: &Text) {
    px.fill(0);
    let (w, h) = (layout.width as f32, layout.height as f32);
    let shape = Shape::everywhere(layout.width, layout.height);
    let mut canvas = Canvas { px, width: layout.width, height: layout.height };
    let r = h / 2.0;
    canvas.fill_box(&shape, 0.0, 0.0, w, h, r, PANEL, FILL);
    canvas.stroke_box(&shape, 0.0, 0.0, w, h, r, 1.0, WHITE, EDGE, true);
    let (bar_w, gap, most) = ((BAR_W * scale).round(), (BAR_GAP * scale).round(), BARS_H * scale);
    let bottom = ((h + most) / 2.0).round();
    let x0 = (PAD_X * scale).round();
    for i in 0..BARS {
        let bar_h = (most * f32::from(i + 1) / f32::from(BARS)).round();
        let x = x0 + f32::from(i) * (bar_w + gap);
        let (color, alpha) = if i < bars { (INK, 1.0) } else { (WHITE, 0.22) };
        canvas.fill_box(&shape, x, bottom - bar_h, bar_w, bar_h, 1.0 * scale, color, alpha);
    }
    let y = ((h - text.height as f32) / 2.0).round();
    canvas.text(&shape, text, layout.text_x, y, INK, 0.94, w);
}

struct State {
    hwnd: HWND,
    owner: HWND,
    signal: Option<Signal>,
    pinned: bool,
    shown: bool,
    face: Option<Vec<u16>>,
    /// The numbers, made for a scale.
    text: Option<(f32, Text)>,
    /// The widest the numbers have been since they came: the pill only
    /// grows, so its edge doesn't move as they change.
    room: f32,
    layout: Layout,
    surface: Option<Surface>,
    /// Where the window is on the screen.
    at: POINT,
    /// How much of it shows, 0 to 1, and how much should.
    alpha: f32,
    goal: f32,
    stepped: Instant,
    sensing: bool,
}

impl State {
    fn new(hwnd: HWND, owner: HWND) -> Self {
        State {
            hwnd,
            owner,
            signal: None,
            pinned: false,
            shown: false,
            face: None,
            text: None,
            room: 0.0,
            layout: Layout::new(0.0, 1.0),
            surface: None,
            at: POINT::default(),
            alpha: 1.0,
            goal: 1.0,
            stepped: Instant::now(),
            sensing: false,
        }
    }

    fn set_signal(&mut self, signal: Option<Signal>) {
        if signal != self.signal {
            if signal.is_none() {
                self.room = 0.0;
            }
            self.signal = signal;
            self.text = None;
            self.update();
        }
    }

    fn set_pinned(&mut self, pinned: bool) {
        if pinned != self.pinned {
            self.pinned = pinned;
            self.room = 0.0;
            self.update();
        }
    }

    /// Shows the stats as they are now where they go, or hides them.
    fn update(&mut self) {
        let Some(signal) = self.signal.as_ref().filter(|_| self.pinned) else {
            self.hide();
            return;
        };
        // SAFETY: plain queries on our own windows.
        let (r, dpi) = unsafe {
            let mut r = RECT::default();
            let _ = GetWindowRect(self.owner, &mut r);
            (r, GetDpiForWindow(self.owner).max(96))
        };
        let scale = dpi as f32 / 96.0;
        if self.text.as_ref().is_none_or(|(s, _)| *s != scale) {
            let face = self.face.get_or_insert_with(ui_face);
            let words = if signal.detail.is_empty() { &signal.words } else { &signal.detail };
            self.text = Some((scale, render_text(words, face, TEXT_PX * scale, false, 0)));
            if self.layout.height != (PILL_H * scale).round() as i32 {
                self.room = 0.0;
            }
        }
        let Some((_, text)) = self.text.as_ref() else { return };
        self.room = self.room.max(text.width as f32);
        self.layout = Layout::new(self.room, scale);
        let (w, h) = (self.layout.width, self.layout.height);
        self.at = POINT {
            x: r.right - (INSET_RIGHT * scale).round() as i32 - w,
            y: r.top + (INSET_TOP * scale).round() as i32,
        };
        if self.surface.as_ref().is_none_or(|s| (s.width, s.height) != (w, h)) {
            self.surface = Surface::new(w, h).ok();
        }
        let Some(surface) = self.surface.as_mut() else { return };
        paint(surface.pixels(), self.layout, scale, signal.bars, text);
        self.present();
        // SAFETY: our own window, drawn just now, and its timer.
        unsafe {
            if !self.shown {
                let _ = ShowWindow(self.hwnd, SW_SHOWNA);
                self.shown = true;
            }
            if !self.sensing {
                SetTimer(Some(self.hwnd), TIMER_NEAR, SENSE_EVERY.as_millis() as u32, None);
                self.sensing = true;
            }
        }
    }

    fn hide(&mut self) {
        // SAFETY: our own window and its timer.
        unsafe {
            if self.shown {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                self.shown = false;
            }
            if self.sensing {
                let _ = KillTimer(Some(self.hwnd), TIMER_NEAR);
                self.sensing = false;
            }
        }
        self.surface = None;
    }

    /// Puts what was painted on the screen, as much of it as shows now.
    fn present(&mut self) {
        let Some(surface) = self.surface.as_ref() else { return };
        let size = SIZE { cx: self.layout.width, cy: self.layout.height };
        // SAFETY: our own layered window and the DIB selected into
        // `surface.dc`.
        unsafe {
            let _ = GdiFlush();
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (self.alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&self.at),
                Some(&size),
                Some(surface.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    /// Fades away while the pointer is near, and back once it leaves.
    fn sense(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.stepped).as_secs_f32();
        self.stepped = now;
        let mut p = POINT::default();
        // SAFETY: plain queries.
        let (got, dpi) = unsafe { (GetCursorPos(&mut p).is_ok(), GetDpiForWindow(self.owner).max(96)) };
        let near = (NEAR * dpi as f32 / 96.0).round() as i32;
        let (l, at) = (self.layout, self.at);
        let close = got
            && p.x >= at.x - near
            && p.x < at.x + l.width + near
            && p.y >= at.y - near
            && p.y < at.y + l.height + near;
        self.goal = if close { FADED } else { 1.0 };
        if self.alpha == self.goal {
            return;
        }
        self.alpha = if animations_on() {
            let step = dt.min(0.1) / FADE.as_secs_f32();
            if self.goal < self.alpha { (self.alpha - step).max(self.goal) } else { (self.alpha + step).min(self.goal) }
        } else {
            self.goal
        };
        self.present();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pill_fits_its_meter_and_numbers() {
        let l = Layout::new(100.0, 1.0);
        assert_eq!(l.height, 24);
        assert_eq!(l.text_x, PAD_X + meter_width(1.0) + METER_GAP);
        assert_eq!(l.width as f32, l.text_x + 100.0 + PAD_X);
        let big = Layout::new(200.0, 1.5);
        assert_eq!(big.height, 36);
        assert!(big.width > 2 * l.width - 30);
    }

    /// Writes the pill as it looks into the temporary folder, to be
    /// looked at: `cargo test -p otherdesk-platform stats_picture -- --ignored`.
    #[test]
    #[ignore = "writes a picture to look at"]
    fn stats_picture() {
        let face = ui_face();
        for (scale, bars, numbers) in [(1.0, 4, "4 ms · 18.4 Mbit/s · 60 fps"), (1.5, 2, "92 ms · 3.1 Mbit/s · 30 fps")]
        {
            let text = render_text(numbers, &face, TEXT_PX * scale, false, 0);
            let layout = Layout::new(text.width as f32, scale);
            let (w, h) = (layout.width, layout.height);
            let mut px = vec![0u8; (w * h * 4) as usize];
            paint(&mut px, layout, scale, bars, &text);
            // Over a light picture and a dark one.
            for (name, under) in [("light", 0xE8u8), ("dark", 0x20u8)] {
                let mut rgb = Vec::with_capacity((w * h * 3) as usize);
                for p in px.as_chunks::<4>().0 {
                    let keep = 1.0 - f32::from(p[3]) / 255.0;
                    for c in [2, 1, 0] {
                        rgb.push((f32::from(p[c]) + f32::from(under) * keep).round().min(255.0) as u8);
                    }
                }
                let path = std::env::temp_dir().join(format!("otherdesk-stats-{scale}-{name}.png"));
                let mut encoder = png::Encoder::new(std::fs::File::create(&path).unwrap(), w as u32, h as u32);
                encoder.set_color(png::ColorType::Rgb);
                encoder.write_header().unwrap().write_image_data(&rgb).unwrap();
                println!("{}", path.display());
            }
        }
    }
}
