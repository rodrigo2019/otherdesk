//! The notch: a small dark tab of glass at the top middle of a viewer
//! window, docked to the edge like a real notch. When the pointer comes
//! near, its lower edge rises toward it like a tide, more the nearer it
//! gets, but never past it: dive in closer and the tide draws back ahead
//! of the pointer. When the pointer rests on it, it grows into a frosted
//! panel with a live thumbnail of each of the other computer's monitors,
//! and clicking one shows it; under them, buttons for the shortcuts
//! Windows keeps to itself (Task Manager, Lock), which no key pressed
//! here can send, one turning the other computer's sound on and off
//! here, and one keeping the connection's stats on the screen; at the
//! bottom, how good the connection is, with a signal meter and its
//! numbers. It is drawn here, in software, into a window
//! with per-pixel alpha (rounded corners, a soft shadow, springs and eased
//! animation, crisp at any scale), and never takes the keyboard from the
//! viewer.
//!
//! The window lives on the viewer's thread; its state is kept in a
//! thread-local, as the viewer's is.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, FW_NORMAL, FW_SEMIBOLD, GdiFlush, GetDC, GetTextExtentPoint32W,
    GetTextFaceW, HALFTONE, HBITMAP, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, ReleaseDC, SRCCOPY, SelectObject,
    SetBkMode, SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchBlt, TRANSPARENT, TextOutW,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, GA_ROOT, GetAncestor, GetCursorPos, GetWindowRect,
    HTCLIENT, HTTRANSPARENT, IDC_ARROW, KillTimer, LoadCursorW, MA_NOACTIVATE, RegisterClassW,
    SPI_GETCLIENTAREAANIMATION, SW_HIDE, SW_SHOWNA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetTimer, ShowWindow,
    SystemParametersInfoW, ULW_ALPHA, UpdateLayeredWindow, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    WindowFromPoint,
};
use windows::core::{PCWSTR, w};

use crate::Result;
use crate::clipboard::os_error;
use crate::input::Shortcut;
use crate::screen::{Frame, Monitor, Signal};

const CLASS: PCWSTR = w!("OtherdeskViewerNotch");
/// The pointer left a window that asked to be told (`TrackMouseEvent`).
const WM_MOUSELEAVE: u32 = 0x02A3;

const TIMER_FRAME: usize = 1;
const TIMER_OPEN: usize = 2;
const TIMER_CLOSE: usize = 3;
/// Feels for the pointer coming near, and refreshes the glass behind.
const TIMER_NEAR: usize = 4;
const SENSE_EVERY: Duration = Duration::from_millis(33);
const BACKDROP_EVERY: Duration = Duration::from_millis(200);

/// How long the pointer rests on the tab before it opens, so passing by on
/// the way to the other computer's own top edge doesn't open it.
const DWELL: Duration = Duration::from_millis(120);
/// How long the pointer may be away before it closes.
const GRACE: Duration = Duration::from_millis(260);
const OPENING: Duration = Duration::from_millis(300);
const CLOSING: Duration = Duration::from_millis(220);
/// Without Windows' animations: a short fade only.
const FADING: Duration = Duration::from_millis(120);
const GLIDE: Duration = Duration::from_millis(280);
const HOVERING: Duration = Duration::from_millis(120);
const THUMB_FADE: Duration = Duration::from_millis(160);

// Sizes in pixels at 100%, scaled by the window's DPI.
/// The notch at rest: a small tab hanging from the top edge, its corners
/// rounded below and joined to the edge by concave ears, as the panel is.
const NOTCH_W: f32 = 52.0;
const NOTCH_H: f32 = 7.0;
const NOTCH_RADIUS: f32 = 3.5;
const NOTCH_EAR: f32 = 4.0;
/// How far off the pointer is felt, across and down: only close by.
const REACH_X: f32 = 90.0;
const REACH_Y: f32 = 60.0;
/// The tide: how far the lower edge rises toward the pointer at most, how
/// far either side of its crest it reaches, and how far short of the pointer it always stops.
const TIDE: f32 = 6.0;
const TIDE_W: f32 = 17.0;
const CLEARANCE: f32 = 3.0;
/// Springs (stiffness, damping). The tide rises with a little weight, a
/// touch over, and ebbs quicker; it slides along with the pointer.
const TIDE_SPRING: (f32, f32) = (170.0, 13.0);
const EBB_SPRING: (f32, f32) = (320.0, 24.0);
const SLIDE_SPRING: (f32, f32) = (220.0, 26.0);
/// The shadow at rest: small and close, so the notch reads on dark
/// pictures too.
const REST_SHADOW: (f32, f32, f32) = (1.0, 5.0, 0.35);
/// Where the pointer opens the notch: wider and taller than it looks.
const HOT_W: f32 = 180.0;
const HOT_H: f32 = 16.0;
const PAD_X: f32 = 12.0;
const PAD_TOP: f32 = 10.0;
const PAD_BOTTOM: f32 = 6.0;
const GAP: f32 = 10.0;
const THUMB_H: f32 = 92.0;
const CARD_MIN_W: f32 = 132.0;
const CARD_MAX_W: f32 = 200.0;
const LABEL_H: f32 = 28.0;
const THUMB_RADIUS: f32 = 7.0;
const PANEL_RADIUS: f32 = 16.0;
/// The shortcut buttons: their height, the room inside them, between
/// their name and keys and between keys, above them under the monitors,
/// and below them.
const KEY_H: f32 = 30.0;
const KEY_PAD_X: f32 = 10.0;
const KEY_NAME_GAP: f32 = 12.0;
const KEYCAP_GAP: f32 = 3.0;
const KEY_RADIUS: f32 = 8.0;
const KEYS_TOP: f32 = 4.0;
const KEYS_BOTTOM: f32 = 10.0;
/// The connection's line: its height, the room above it under the rest
/// and below it, and its signal meter (bars, their width and the room
/// between them and after the meter) and the room between its words and
/// numbers.
const LINE_H: f32 = 22.0;
const LINE_TOP: f32 = 4.0;
const LINE_BOTTOM: f32 = 8.0;
pub(super) const BARS: u8 = 4;
const BAR_W: f32 = 3.0;
const BAR_GAP: f32 = 2.0;
const BARS_H: f32 = 12.0;
const METER_GAP: f32 = 8.0;
const WORDS_GAP: f32 = 8.0;
/// The concave curves joining the panel to the screen's edge.
const EAR: f32 = 10.0;
const SHADOW_BLUR: f32 = 30.0;
const SHADOW_Y: f32 = 10.0;
const SHADOW_ALPHA: f32 = 0.5;
/// Room around the panel for its shadow.
const MARGIN: f32 = 32.0;
const SETTLE: f32 = 6.0;

pub(super) const PANEL: [f32; 3] = rgb(0x12, 0x12, 0x14);
/// Over the blurred picture behind it, the panel is this much tint.
const TINT: f32 = 0.76;
/// The picture behind the panel is kept this many times smaller.
const BACKDROP_DOWN: i32 = 4;
const PLACEHOLDER_TOP: [f32; 3] = rgb(0x22, 0x22, 0x27);
const PLACEHOLDER_BOTTOM: [f32; 3] = rgb(0x18, 0x18, 0x1C);
const LETTERBOX: [f32; 3] = rgb(0x0B, 0x0B, 0x0D);
pub(super) const INK: [f32; 3] = rgb(0xF4, 0xF4, 0xF6);
const INK_SOFT: [f32; 3] = rgb(0xA1, 0xA1, 0xAA);
pub(super) const WHITE: [f32; 3] = [1.0, 1.0, 1.0];
/// Windows 11's default accent, on dark surfaces.
const DEFAULT_ACCENT: [f32; 3] = rgb(0x4C, 0xC2, 0xFF);
/// Monitors not under the pointer, nor showing, are this bright.
const DIMMED: f32 = 0.72;

const fn rgb(r: u8, g: u8, b: u8) -> [f32; 3] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]
}

/// Asks for thumbnails fitting a size, or stops them with `None`.
pub(crate) type Ask = dyn Fn(Option<(u32, u32)>);

/// What the notch does with the person's choices.
pub(crate) struct Hooks {
    /// Show monitor `i`.
    pub pick: Box<dyn Fn(usize)>,
    /// Send thumbnails fitting this size, or stop with `None`.
    pub thumbnails: Box<Ask>,
    /// Do a shortcut on the other computer.
    pub shortcut: Box<dyn Fn(Shortcut)>,
    /// Play the other computer's sound here, or not.
    pub sound: Box<dyn Fn(bool)>,
    /// Keep the connection's stats on the screen, or not.
    pub pin: Box<dyn Fn(bool)>,
    /// Capture the keyboard and mouse for a game.
    pub game: Box<dyn Fn()>,
}

thread_local! {
    static NOTCH: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// The notch of the viewer window on this thread.
pub(crate) struct Notch {
    hwnd: HWND,
}

impl Notch {
    /// Makes the notch for `owner`, hidden until there are monitors to
    /// pick from.
    pub fn create(owner: HWND, instance: HMODULE, hooks: Hooks) -> Result<Self> {
        let fail = |e: windows::core::Error| os_error("opening a window", e);
        // SAFETY: plain window creation on this thread, which runs its
        // message loop.
        let hwnd = unsafe {
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(notch_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            // Fails harmlessly when another viewer registered it already.
            RegisterClassW(&wc);
            // Owned by the viewer, so it stays above it and on its
            // desktop; it never takes the keyboard.
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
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
        NOTCH.with(|n| *n.borrow_mut() = Some(State::new(hwnd, owner, hooks)));
        Ok(Notch { hwnd })
    }

    /// The other computer's monitors and which one shows; `wanted` false
    /// leaves them out (one monitor, or no one to tell the choice to).
    pub fn set_monitors(&self, monitors: Vec<Monitor>, showing: usize, wanted: bool) {
        with(|s| s.set_monitors(monitors, showing, wanted));
    }

    /// The shortcuts to offer: the ones the other computer can do, while
    /// it takes our keys; none otherwise. With neither monitors to pick nor
    /// shortcuts, the notch hides.
    pub fn set_keys(&self, keys: Vec<Shortcut>) {
        with(|s| s.set_keys(keys));
    }

    /// Whether the other computer's sound plays here, for its button;
    /// `None` without one (it doesn't share its sound).
    pub fn set_sound(&self, sound: Option<bool>) {
        with(|s| s.set_sound(sound));
    }

    /// Whether the connection's stats stay on the screen, for their
    /// button; `None` without one.
    pub fn set_pin(&self, pin: Option<bool>) {
        with(|s| s.set_pin(pin));
    }

    /// Offer game controls while connected. Hide the tab during play.
    pub fn set_game(&self, game: Option<bool>) {
        with(|s| {
            if s.game != game {
                s.game = game;
                s.key_labels = None;
                s.refresh(false);
            }
        });
    }

    /// How the connection is doing, shown at the bottom; `None` hides it.
    pub fn set_signal(&self, signal: Option<Signal>) {
        with(|s| s.set_signal(signal));
    }

    /// A new thumbnail of monitor `monitor`.
    pub fn thumbnail(&self, monitor: usize, frame: Frame) {
        with(|s| s.thumbnail(monitor, frame));
    }

    /// Follows the viewer window after it moved, changed size or scale.
    pub fn place(&self) {
        with(State::relayout);
    }
}

impl Drop for Notch {
    fn drop(&mut self) {
        let _ = self.hwnd;
        NOTCH.with(|n| n.borrow_mut().take());
    }
}

fn with(f: impl FnOnce(&mut State)) {
    NOTCH.with(|n| {
        if let Ok(mut n) = n.try_borrow_mut()
            && let Some(s) = n.as_mut()
        {
            f(s);
        }
    });
}

extern "system" fn notch_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled = NOTCH.with(|n| {
        let mut n = n.try_borrow_mut().ok()?;
        let s = n.as_mut().filter(|s| s.hwnd == hwnd)?;
        let at = || (f32::from(lparam.0 as u16 as i16), f32::from((lparam.0 >> 16) as u16 as i16));
        match msg {
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_NCHITTEST => {
                // Screen coordinates: the shadow and the empty room around
                // the panel let the pointer through to the viewer.
                let mut r = RECT::default();
                // SAFETY: a plain query on our own window.
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut r);
                }
                let (x, y) = at();
                let hit = s.hits(x - r.left as f32, y - r.top as f32);
                Some(LRESULT(if hit { HTCLIENT as isize } else { HTTRANSPARENT as isize }))
            }
            WM_MOUSEMOVE => {
                let (x, y) = at();
                s.pointer_moved(x, y);
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                s.pointer_left();
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let (x, y) = at();
                s.pressed(x, y);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = at();
                s.released(x, y);
                Some(LRESULT(0))
            }
            WM_TIMER => {
                s.timer(wparam.0);
                Some(LRESULT(0))
            }
            _ => None,
        }
    });
    // SAFETY: default handling for everything else.
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

/// A value moving from one number to another over a while, on a curve.
#[derive(Clone, Copy)]
struct Tween {
    from: f32,
    to: f32,
    start: Instant,
    length: Duration,
    curve: Curve,
}

#[derive(Clone, Copy)]
enum Curve {
    /// Quick start, long gentle landing: things arriving.
    Arrive,
    /// For things leaving.
    Leave,
    Linear,
}

impl Curve {
    fn at(self, t: f32) -> f32 {
        match self {
            Curve::Arrive => bezier(0.16, 1.0, 0.3, 1.0, t),
            Curve::Leave => bezier(0.4, 0.0, 0.2, 1.0, t),
            Curve::Linear => t,
        }
    }
}

impl Tween {
    fn still(v: f32) -> Self {
        Tween { from: v, to: v, start: Instant::now(), length: Duration::ZERO, curve: Curve::Linear }
    }

    fn value(&self, now: Instant) -> f32 {
        let t = self.progress(now);
        self.from + (self.to - self.from) * self.curve.at(t)
    }

    fn progress(&self, now: Instant) -> f32 {
        if self.length.is_zero() {
            return 1.0;
        }
        (now.saturating_duration_since(self.start).as_secs_f32() / self.length.as_secs_f32()).clamp(0.0, 1.0)
    }

    fn done(&self, now: Instant) -> bool {
        self.progress(now) >= 1.0
    }

    /// Heads for `to` from wherever it is now, taking the share of `full`
    /// the distance left calls for.
    fn retarget(&mut self, to: f32, full: Duration, curve: Curve, now: Instant) {
        if self.to == to {
            return;
        }
        let from = self.value(now);
        let share = ((to - from).abs()).clamp(0.25, 1.0);
        *self = Tween { from, to, start: now, length: full.mul_f32(share), curve };
    }
}

/// CSS's `cubic-bezier(x1, y1, x2, y2)` at `x`.
fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    let at = |a: f32, b: f32, t: f32| 3.0 * a * t * (1.0 - t).powi(2) + 3.0 * b * t * t * (1.0 - t) + t.powi(3);
    // Find t for x by bisection: monotonic for the curves used here.
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if at(x1, x2, mid) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    at(y1, y2, (lo + hi) / 2.0)
}

/// A value pulled toward a goal by a spring: moves with some weight.
#[derive(Clone, Copy, Debug)]
struct Spring {
    at: f32,
    speed: f32,
}

impl Spring {
    fn still(at: f32) -> Self {
        Spring { at, speed: 0.0 }
    }

    /// Moves toward `to` for `dt` seconds; true while still moving.
    fn step(&mut self, to: f32, dt: f32, (stiff, damp): (f32, f32)) -> bool {
        // Small steps, so it stays steady when a frame comes late.
        let n = (dt / 0.004).ceil().clamp(1.0, 32.0);
        let h = dt / n;
        for _ in 0..n as usize {
            self.speed += (stiff * (to - self.at) - damp * self.speed) * h;
            self.at += self.speed * h;
        }
        let moving = (to - self.at).abs() > 0.02 || self.speed.abs() > 0.2;
        if !moving {
            *self = Spring::still(to);
        }
        moving
    }
}

/// The tide under the notch: where across, and how high (pixels).
#[derive(Clone, Copy, Debug)]
struct Tide {
    x: Spring,
    height: Spring,
}

impl Tide {
    fn still(x: f32) -> Self {
        Tide { x: Spring::still(x), height: Spring::still(0.0) }
    }
}

/// The notch's edges at rest in a window `middle` across, at `scale`:
/// left, right, bottom (its top is the window's).
fn notch_rect(middle: f32, scale: f32) -> (f32, f32, f32) {
    let half = NOTCH_W * scale / 2.0;
    (middle - half, middle + half, NOTCH_H * scale)
}

/// Where along the notch the tide rises for a pointer at `x`: under it,
/// kept off the rounded corners.
fn tide_x(middle: f32, scale: f32, x: f32) -> f32 {
    let (left, right, _) = notch_rect(middle, scale);
    let end = (NOTCH_RADIUS + 0.55 * TIDE_W) * scale;
    x.clamp(left + end, right - end)
}

/// How high the tide wants to be for a pointer felt this strongly
/// (`pull`), `below` pixels under the notch's edge: higher the nearer,
/// but always short of the pointer.
fn tide_goal(pull: f32, below: f32, scale: f32) -> f32 {
    (TIDE * scale * pull).min(room(below, scale))
}

/// How far the tide may rise toward a pointer `below` pixels under the
/// notch's edge.
fn room(below: f32, scale: f32) -> f32 {
    (below - CLEARANCE * scale).max(0.0)
}

/// How strongly a pointer at `x`, `y` (in the window) is felt by a notch
/// at `middle`, at `scale`: 1 right by it, falling away fast.
fn pull_at(middle: f32, scale: f32, x: f32, y: f32) -> f32 {
    let (left, right, bottom) = notch_rect(middle, scale);
    // From the notch itself, not its middle.
    let across = (x - x.clamp(left, right)) / (REACH_X * scale);
    let down = (y - bottom).max(0.0) / (REACH_Y * scale);
    let t = (1.0 - (across * across + down * down).sqrt()).clamp(0.0, 1.0);
    let t = t * t * (3.0 - 2.0 * t);
    t * t
}

/// One monitor's card, in window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Card {
    x: f32,
    y: f32,
    /// The thumbnail's size; the label goes under it.
    w: f32,
    h: f32,
}

impl Card {
    fn contains(&self, x: f32, y: f32, scale: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h + LABEL_H * scale
    }
}

/// A shortcut's button, in window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Button {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Button {
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// Where everything goes, for the monitors, shortcuts and scale at hand.
#[derive(Clone, Debug, PartialEq)]
struct Layout {
    scale: f32,
    width: i32,
    height: i32,
    /// The middle of the panel, across.
    middle: f32,
    panel_w: f32,
    panel_h: f32,
    cards: Vec<Card>,
    /// The buttons under the cards, in reading order.
    keys: Vec<Button>,
    /// The connection's line, at the bottom.
    line: Option<Button>,
}

impl Layout {
    /// For `monitors`, shortcut buttons `keys` wide and the connection's
    /// line `line` wide (in pixels) at `scale` (1 at 100%), no wider than
    /// `room`.
    fn new(monitors: &[Monitor], keys: &[f32], line: Option<f32>, scale: f32, room: f32) -> Layout {
        let widths: Vec<f32> = monitors
            .iter()
            .map(|m| {
                let shape = f32::from(m.width.max(1)) / f32::from(m.height.max(1));
                (THUMB_H * shape).clamp(CARD_MIN_W, CARD_MAX_W)
            })
            .collect();
        let n = widths.len() as f32;
        // Many monitors on a small screen: smaller cards (the room
        // between them stays).
        let spare = room / scale - 2.0 * MARGIN - 2.0 * PAD_X - GAP * (n - 1.0).max(0.0);
        let fit = (spare / widths.iter().sum::<f32>().max(1.0)).clamp(0.4, 1.0);
        let thumb_h = (THUMB_H * fit * scale).round();
        let (pad, gap) = ((PAD_X * scale).round(), (GAP * scale).round());
        let cards_w: Vec<f32> = widths.iter().map(|w| (w * fit * scale).round()).collect();
        let row = |widths: &[f32]| widths.iter().sum::<f32>() + gap * (widths.len() as f32 - 1.0).max(0.0);
        // Keep Game and the exit hint reachable at high display scaling.
        // Prefer balanced rows when the buttons no longer fit side by side.
        let available = room - 2.0 * (pad + (MARGIN * scale).round());
        let columns = (1..=keys.len())
            .map(|rows| keys.len().div_ceil(rows))
            .find(|&n| keys.chunks(n).all(|buttons| row(buttons) <= available))
            .unwrap_or(1);
        let cards_row = row(&cards_w);
        let keys_row = keys.chunks(columns).map(row).fold(0.0, f32::max);
        let panel_w = 2.0 * pad + cards_row.max(keys_row).max(line.unwrap_or(0.0));
        // Down the panel: the cards, their labels, then the shortcuts.
        let mut y = (PAD_TOP * scale).round();
        let cards_y = y;
        if !cards_w.is_empty() {
            y += thumb_h + (LABEL_H * scale).round();
        }
        let keys_y = if cards_w.is_empty() { y } else { y + (KEYS_TOP * scale).round() };
        let key_h = (KEY_H * scale).round();
        let keys_bottom = keys_y + key_h + keys.len().div_ceil(columns).saturating_sub(1) as f32 * (key_h + gap);
        let line_h = (LINE_H * scale).round();
        // The connection's line under everything else.
        let line_y = match (cards_w.is_empty(), keys.is_empty()) {
            (true, true) => y,
            (_, false) => keys_bottom + (LINE_TOP * scale).round(),
            (false, true) => y + (LINE_TOP * scale).round(),
        };
        let panel_h = match line {
            Some(_) => line_y + line_h + (LINE_BOTTOM * scale).round(),
            None if keys.is_empty() => y + (PAD_BOTTOM * scale).round(),
            None => keys_bottom + (KEYS_BOTTOM * scale).round(),
        };
        let width = (panel_w + 2.0 * (MARGIN * scale).round()).max(HOT_W * scale).ceil() as i32 & !1;
        let height = (panel_h + (MARGIN * scale + SHADOW_Y * scale).round()).ceil() as i32;
        let middle = width as f32 / 2.0;
        // Each row in the middle.
        let lay = |widths: &[f32], row: f32| {
            let mut x = (middle - row / 2.0).round();
            widths
                .iter()
                .map(|&w| {
                    let at = x;
                    x += w + gap;
                    at
                })
                .collect::<Vec<f32>>()
        };
        let cards = lay(&cards_w, cards_row)
            .into_iter()
            .zip(&cards_w)
            .map(|(x, &w)| Card { x, y: cards_y, w, h: thumb_h })
            .collect();
        let keys = keys
            .chunks(columns)
            .enumerate()
            .flat_map(|(i, buttons)| {
                let y = keys_y + i as f32 * (key_h + gap);
                lay(buttons, row(buttons)).into_iter().zip(buttons).map(move |(x, &w)| Button { x, y, w, h: key_h })
            })
            .collect();
        let line = line.map(|w| Button { x: (middle - w / 2.0).round(), y: line_y, w, h: line_h });
        Layout { scale, width, height, middle, panel_w, panel_h, cards, keys, line }
    }

    /// The biggest thumbnail any card shows, in pixels.
    fn thumbnail_size(&self) -> (u32, u32) {
        let w = self.cards.iter().map(|c| c.w).fold(0.0, f32::max);
        let h = self.cards.first().map_or(0.0, |c| c.h);
        (w.max(1.0) as u32, h.max(1.0) as u32)
    }
}

type Size = (u32, u32);

/// A monitor's latest thumbnail, and how it shows on its card.
struct Thumb {
    frame: Frame,
    came: Instant,
    /// Made for this size: the card's thumbnail, letterboxed.
    fitted: Option<(Size, Vec<[f32; 3]>)>,
}

/// A line of text, drawn once: how much each pixel is covered.
pub(super) struct Text {
    pub width: i32,
    pub height: i32,
    coverage: Vec<u8>,
}

/// A card's labels, made for one scale.
struct Labels {
    number: Text,
    size: Text,
    main: Option<Text>,
}

/// A shortcut button's name and keys, made for one scale; the sound's
/// and the stats' buttons' names and whether each is on.
struct KeyLabel {
    name: Text,
    caps: Vec<Text>,
    on: bool,
}

/// The connection's line, made for one scale: its words and numbers.
struct LineLabel {
    words: Text,
    detail: Text,
}

impl LineLabel {
    /// How wide the line is, in pixels at `scale`: the meter, the words,
    /// the numbers.
    fn width(&self, scale: f32) -> f32 {
        meter_width(scale)
            + (METER_GAP * scale).round()
            + self.words.width as f32
            + if self.detail.width > 0 { (WORDS_GAP * scale).round() + self.detail.width as f32 } else { 0.0 }
    }
}

/// How wide the signal meter is, in pixels at `scale`.
fn meter_width(scale: f32) -> f32 {
    let n = f32::from(BARS);
    ((BAR_W * n + BAR_GAP * (n - 1.0)) * scale).round()
}

impl KeyLabel {
    /// How wide its button is, in pixels at `scale`.
    fn width(&self, scale: f32) -> f32 {
        let caps: i32 = self.caps.iter().map(|c| c.width).sum();
        let gaps = (KEYCAP_GAP * scale).round() * (self.caps.len() as f32 - 1.0).max(0.0);
        let apart = if self.caps.is_empty() { 0.0 } else { (KEY_NAME_GAP * scale).round() };
        (2.0 * KEY_PAD_X * scale).round() + self.name.width as f32 + apart + caps as f32 + gaps
    }
}

struct State {
    hwnd: HWND,
    owner: HWND,
    hooks: Hooks,
    monitors: Vec<Monitor>,
    showing: usize,
    /// There are monitors to pick from, and someone to tell the choice to.
    picking: bool,
    /// The shortcuts offered, if any.
    keys: Vec<Shortcut>,
    /// Whether the other computer's sound plays here, when it shares it:
    /// its button comes after the shortcuts.
    sound: Option<bool>,
    /// Whether the connection's stats stay on the screen, while there is a
    /// connection to show.
    pin: Option<bool>,
    game: Option<bool>,
    /// How the connection is doing, while streaming: a line at the bottom.
    signal: Option<Signal>,
    line_label: Option<(f32, LineLabel)>,
    /// The widest the line has been since it came: it only grows, so the
    /// panel doesn't change size as its numbers do.
    line_room: f32,
    /// Any of them: the notch shows.
    wanted: bool,
    shown: bool,
    layout: Layout,
    /// Where the window is on the screen.
    at: POINT,
    /// How open it is, 0 to 1.
    open: Tween,
    /// Whether it is opening (or open) rather than closing (or closed).
    opening: bool,
    asking: bool,
    /// What the pointer is on, and what it pressed: cards first, then the
    /// shortcuts' buttons, counted on from the cards.
    hover: Option<usize>,
    hovers: Vec<Tween>,
    pressed: Option<usize>,
    /// The ring around the monitor showing, by card (fractional between).
    ring: Tween,
    thumbs: Vec<Option<Thumb>>,
    labels: Option<(f32, Vec<Labels>)>,
    key_labels: Option<(f32, Vec<KeyLabel>)>,
    tracking: bool,
    animating: bool,
    accent: [f32; 3],
    animations: bool,
    surface: Option<Surface>,
    /// How strongly the pointer is felt, 0 to 1, and where it is across.
    pull: f32,
    pointer_x: f32,
    pointer_y: f32,
    tide: Tide,
    /// When the springs last moved.
    stepped: Instant,
    sensing: bool,
    /// The picture behind the panel, blurred, and when it was taken.
    backdrop: Option<Backdrop>,
    backdrop_at: Instant,
}

impl State {
    fn new(hwnd: HWND, owner: HWND, hooks: Hooks) -> Self {
        State {
            hwnd,
            owner,
            hooks,
            monitors: Vec::new(),
            showing: 0,
            picking: false,
            keys: Vec::new(),
            sound: None,
            pin: None,
            game: None,
            signal: None,
            line_label: None,
            line_room: 0.0,
            wanted: false,
            shown: false,
            layout: Layout::new(&[], &[], None, 1.0, f32::MAX),
            at: POINT::default(),
            open: Tween::still(0.0),
            opening: false,
            asking: false,
            hover: None,
            hovers: Vec::new(),
            pressed: None,
            ring: Tween::still(0.0),
            thumbs: Vec::new(),
            labels: None,
            key_labels: None,
            tracking: false,
            animating: false,
            accent: accent_color(),
            animations: animations_on(),
            surface: None,
            pull: 0.0,
            pointer_x: 0.0,
            pointer_y: 0.0,
            tide: Tide::still(0.0),
            stepped: Instant::now(),
            sensing: false,
            backdrop: None,
            backdrop_at: Instant::now(),
        }
    }

    fn set_monitors(&mut self, monitors: Vec<Monitor>, showing: usize, wanted: bool) {
        let now = Instant::now();
        if monitors != self.monitors {
            self.thumbs = (0..monitors.len()).map(|_| None).collect();
            // Made again for the new cards when laid out.
            self.hovers.clear();
            self.labels = None;
            self.hover = None;
            self.pressed = None;
            self.monitors = monitors;
            self.ring = Tween::still(showing as f32);
        } else if showing != self.showing {
            self.ring.retarget(showing as f32, GLIDE, Curve::Arrive, now);
        }
        self.showing = showing;
        self.picking = wanted && self.monitors.len() >= 2;
        self.refresh(true);
    }

    fn set_keys(&mut self, keys: Vec<Shortcut>) {
        if keys != self.keys {
            self.keys = keys;
            self.key_labels = None;
            self.refresh(false);
        }
    }

    fn set_sound(&mut self, sound: Option<bool>) {
        if sound != self.sound {
            self.sound = sound;
            self.key_labels = None;
            self.refresh(false);
        }
    }

    fn set_pin(&mut self, pin: Option<bool>) {
        if pin != self.pin {
            self.pin = pin;
            self.key_labels = None;
            self.refresh(false);
        }
    }

    fn set_signal(&mut self, signal: Option<Signal>) {
        if signal == self.signal {
            return;
        }
        let came_or_went = signal.is_some() != self.signal.is_some();
        self.signal = signal;
        self.line_label = None;
        if came_or_went {
            self.line_room = 0.0;
            self.refresh(false);
            return;
        }
        // Laid out again only if the line grew; redrawn only if it shows.
        let scale = self.layout.scale;
        if self.line_width(scale).is_some_and(|w| w > self.line_room) {
            self.relayout();
        } else if self.opening || self.animating {
            self.redraw();
        }
    }

    /// Shows or hides the notch and lays it out for what it offers now;
    /// `restart` asks a new stream for thumbnails again.
    fn refresh(&mut self, restart: bool) {
        self.wanted = match self.game {
            Some(playing) => !playing,
            None => {
                self.picking
                    || !self.keys.is_empty()
                    || self.sound.is_some()
                    || self.pin.is_some()
                    || self.signal.is_some()
            }
        };
        if !self.wanted {
            self.close_now();
        }
        self.relayout();
        if self.opening && self.wanted {
            // Thumbnails stop when the stream does; ask the new one.
            if restart && self.picking {
                self.asking = false;
            }
            self.ask(true);
        }
    }

    fn thumbnail(&mut self, monitor: usize, frame: Frame) {
        if let Some(slot) = self.thumbs.get_mut(monitor) {
            let came = slot.as_ref().map_or_else(Instant::now, |t| t.came);
            *slot = Some(Thumb { frame, came, fitted: None });
            self.redraw();
        }
    }

    /// Lays the notch out again for the viewer's size and scale.
    fn relayout(&mut self) {
        // SAFETY: plain queries on our own windows.
        let (r, dpi) = unsafe {
            let mut r = RECT::default();
            let _ = GetWindowRect(self.owner, &mut r);
            (r, GetDpiForWindow(self.owner).max(96))
        };
        let scale = dpi as f32 / 96.0;
        let keys = self.key_widths(scale);
        let line = self.line_width(scale).map(|w| {
            self.line_room = self.line_room.max(w);
            self.line_room
        });
        let cards: &[Monitor] = if self.picking { &self.monitors } else { &[] };
        let layout = Layout::new(cards, &keys, line, scale, (r.right - r.left) as f32);
        let spots = layout.cards.len() + layout.keys.len();
        if self.hovers.len() != spots {
            self.hovers = vec![Tween::still(0.0); spots];
            self.hover = None;
            self.pressed = None;
        }
        if layout != self.layout {
            if layout.scale != self.layout.scale {
                self.labels = None;
                self.line_room = 0.0;
            }
            for t in self.thumbs.iter_mut().flatten() {
                t.fitted = None;
            }
            self.layout = layout;
            self.settle_tide();
        }
        self.at = POINT { x: r.left + (r.right - r.left - self.layout.width) / 2, y: r.top };
        // SAFETY: our own window.
        unsafe {
            if !self.wanted {
                if self.shown {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                    self.shown = false;
                }
                if self.sensing {
                    let _ = KillTimer(Some(self.hwnd), TIMER_NEAR);
                    self.sensing = false;
                }
                return;
            }
            if !self.sensing {
                SetTimer(Some(self.hwnd), TIMER_NEAR, SENSE_EVERY.as_millis() as u32, None);
                self.sensing = true;
            }
        }
        self.redraw();
        if !self.shown {
            // SAFETY: our own window, drawn just now.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNA);
            }
            self.shown = true;
        }
    }

    fn openness(&self, now: Instant) -> f32 {
        self.open.value(now)
    }

    /// Whether the pointer at `x`, `y` (in the window) is on the notch
    /// rather than on the room around it.
    fn hits(&self, x: f32, y: f32) -> bool {
        let l = &self.layout;
        let p = self.openness(Instant::now());
        if p < 0.05 {
            let s = l.scale;
            return (x - l.middle).abs() <= HOT_W * s / 2.0 && y <= HOT_H * s;
        }
        self.shape(p).distance(x, y) <= 0.5
    }

    /// The panel's outline at openness `p`: from the notch at rest, with
    /// its tide, to the full panel.
    fn shape(&self, p: f32) -> Shape {
        let l = &self.layout;
        let s = l.scale;
        let p = if self.animations {
            p
        } else if p > 0.0 {
            1.0
        } else {
            0.0
        };
        let lerp = |a: f32, b: f32| a + (b - a) * p;
        let (_, _, bottom) = notch_rect(l.middle, s);
        // Never past the pointer, even as the spring swings over; gone
        // as the panel grows.
        let mut height = self.tide.height.at;
        if self.pull > 0.0 {
            height = height.min(room(self.pointer_y - bottom, s));
        }
        let height = height.max(0.0) * (1.0 - p / 0.3).max(0.0);
        Shape {
            middle: l.middle,
            w: lerp(NOTCH_W * s, l.panel_w),
            h: lerp(bottom, l.panel_h),
            radius: lerp(NOTCH_RADIUS * s, PANEL_RADIUS * s),
            ear: lerp(NOTCH_EAR * s, EAR * s),
            tide: (height > 0.01).then(|| Swell {
                x: self.tide.x.at,
                height,
                width: TIDE_W * s,
                light: (height / (TIDE * s)).min(1.0),
            }),
        }
    }

    /// Lays the tide down, at once.
    fn settle_tide(&mut self) {
        self.tide = Tide::still(self.layout.middle);
        self.pull = 0.0;
    }

    /// Feels where the pointer is: near the notch, the tide rises toward
    /// it. Also keeps the glass behind an open panel fresh.
    fn sense(&mut self) {
        let mut c = POINT::default();
        // SAFETY: plain queries.
        let over_us = unsafe {
            GetCursorPos(&mut c).is_ok() && {
                let under = WindowFromPoint(c);
                under == self.hwnd || GetAncestor(under, GA_ROOT) == self.owner
            }
        };
        let (x, y) = ((c.x - self.at.x) as f32, (c.y - self.at.y) as f32);
        let l = &self.layout;
        let pull = if over_us { pull_at(l.middle, l.scale, x, y) } else { 0.0 };
        let moved = (x - self.pointer_x).abs() >= 0.5 || (y - self.pointer_y).abs() >= 0.5;
        let changed = (pull - self.pull).abs() > 0.002 || (pull > 0.0 && moved);
        if changed {
            self.pull = pull;
            self.pointer_x = x;
            self.pointer_y = y;
            if !self.animating {
                self.redraw();
            }
        }
        let now = Instant::now();
        if self.opening && self.open.done(now) && now.duration_since(self.backdrop_at) >= BACKDROP_EVERY {
            self.take_backdrop();
            if !self.animating {
                self.redraw();
            }
        }
    }

    fn take_backdrop(&mut self) {
        self.backdrop = Backdrop::take(self.at, self.layout.width, self.layout.height);
        self.backdrop_at = Instant::now();
    }

    /// Moves the tide's springs on to `now`: true while they move.
    fn step_tide(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.stepped).as_secs_f32().min(0.05);
        self.stepped = now;
        let l = &self.layout;
        let s = l.scale;
        let (_, _, bottom) = notch_rect(l.middle, s);
        let x = tide_x(l.middle, s, self.pointer_x);
        // Without Windows' animations, no tide.
        let goal =
            if self.animations && !self.opening { tide_goal(self.pull, self.pointer_y - bottom, s) } else { 0.0 };
        let t = &mut self.tide;
        // Where it rises moves only while it shows.
        if t.height.at < 0.05 && goal > 0.0 {
            t.x = Spring::still(x);
        }
        let spring = if goal < t.height.at { EBB_SPRING } else { TIDE_SPRING };
        let mut moving = t.height.step(goal, dt, spring);
        moving |= t.x.step(x, dt, SLIDE_SPRING);
        moving
    }

    /// The card, or after the cards the shortcut, at `x`, `y`.
    fn spot_at(&self, x: f32, y: f32) -> Option<usize> {
        if self.openness(Instant::now()) < 0.9 {
            return None;
        }
        let l = &self.layout;
        l.cards
            .iter()
            .position(|c| c.contains(x, y, l.scale))
            .or_else(|| l.keys.iter().position(|b| b.contains(x, y)).map(|k| l.cards.len() + k))
    }

    fn pointer_moved(&mut self, x: f32, y: f32) {
        if !self.tracking {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: a filled-in request about our own window.
            self.tracking = unsafe { TrackMouseEvent(&mut track) }.is_ok();
        }
        // SAFETY: our own window's timers.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_CLOSE);
            if !self.opening {
                SetTimer(Some(self.hwnd), TIMER_OPEN, DWELL.as_millis() as u32, None);
            }
        }
        let hover = self.spot_at(x, y);
        if hover != self.hover {
            self.hover = hover;
            self.hovers_follow();
        }
    }

    fn pointer_left(&mut self) {
        self.tracking = false;
        // SAFETY: our own window's timers.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_OPEN);
            if self.opening {
                SetTimer(Some(self.hwnd), TIMER_CLOSE, GRACE.as_millis() as u32, None);
            }
        }
        if self.hover.take().is_some() {
            self.hovers_follow();
        }
        if self.pressed.take().is_some() {
            // SAFETY: harmless when we don't have the mouse.
            unsafe {
                let _ = ReleaseCapture();
            }
        }
    }

    fn pressed(&mut self, x: f32, y: f32) {
        self.pressed = self.spot_at(x, y);
        if self.pressed.is_some() {
            // SAFETY: our own window: the button's release comes here.
            unsafe {
                SetCapture(self.hwnd);
            }
            self.redraw();
        }
    }

    fn released(&mut self, x: f32, y: f32) {
        let Some(i) = self.pressed.take() else { return };
        // SAFETY: we took the mouse when the button went down.
        unsafe {
            let _ = ReleaseCapture();
        }
        let cards = self.layout.cards.len();
        if self.spot_at(x, y) == Some(i) {
            if i >= cards {
                // Keep in the same order as key_widths.
                let k = i - cards;
                let sound_at = self.keys.len();
                let pin_at = sound_at + usize::from(self.sound.is_some());
                if let Some(&shortcut) = self.keys.get(k) {
                    (self.hooks.shortcut)(shortcut);
                } else if let Some(on) = self.sound.filter(|_| k == sound_at) {
                    // Flips here at once; the stream follows.
                    self.set_sound(Some(!on));
                    (self.hooks.sound)(!on);
                } else if let Some(on) = self.pin.filter(|_| k == pin_at) {
                    self.set_pin(Some(!on));
                    (self.hooks.pin)(!on);
                } else if self.game == Some(false) && k == pin_at + usize::from(self.pin.is_some()) {
                    (self.hooks.game)();
                }
            } else if i != self.showing {
                (self.hooks.pick)(i);
                // The ring glides there now; the other side confirms.
                self.showing = i;
                self.ring.retarget(i as f32, GLIDE, Curve::Arrive, Instant::now());
            }
        }
        self.redraw();
    }

    fn hovers_follow(&mut self) {
        let now = Instant::now();
        for (i, t) in self.hovers.iter_mut().enumerate() {
            let to = if self.hover == Some(i) { 1.0 } else { 0.0 };
            t.retarget(to, HOVERING, Curve::Linear, now);
        }
        self.redraw();
    }

    fn timer(&mut self, id: usize) {
        // SAFETY: our own window's timers.
        unsafe {
            if id == TIMER_OPEN || id == TIMER_CLOSE {
                let _ = KillTimer(Some(self.hwnd), id);
            }
        }
        match id {
            TIMER_OPEN => self.set_open(true),
            TIMER_CLOSE => self.set_open(false),
            TIMER_NEAR => self.sense(),
            _ => self.redraw(),
        }
    }

    fn set_open(&mut self, open: bool) {
        if open == self.opening || (open && !self.wanted) {
            return;
        }
        self.opening = open;
        self.animations = animations_on();
        let now = Instant::now();
        let (length, curve) = match (self.animations, open) {
            (false, _) => (FADING, Curve::Linear),
            (true, true) => (OPENING, Curve::Arrive),
            (true, false) => (CLOSING, Curve::Leave),
        };
        self.open.retarget(if open { 1.0 } else { 0.0 }, length, curve, now);
        if open {
            // Thumbnails seen before fade in again only if new.
            self.ring = Tween::still(self.showing as f32);
            // The glass: what is behind, before the panel covers it.
            self.take_backdrop();
        }
        self.ask(open);
        self.redraw();
    }

    fn close_now(&mut self) {
        self.opening = false;
        self.open = Tween::still(0.0);
        self.hover = None;
        self.ask(false);
    }

    fn ask(&mut self, on: bool) {
        // Thumbnails only for cards.
        let on = on && self.picking;
        if on != self.asking {
            self.asking = on;
            (self.hooks.thumbnails)(on.then(|| self.layout.thumbnail_size()));
        }
    }

    /// Draws the notch as it is now, and keeps drawing while it moves.
    fn redraw(&mut self) {
        if !self.wanted {
            return;
        }
        let now = Instant::now();
        self.ensure_labels();
        let (w, h) = (self.layout.width, self.layout.height);
        if self.surface.as_ref().is_none_or(|s| (s.width, s.height) != (w, h)) {
            self.surface = Surface::new(w, h).ok();
        }
        let Some(mut surface) = self.surface.take() else { return };
        let moving = self.paint(surface.pixels(), now);
        // SAFETY: our own layered window and the DIB selected into
        // `surface.dc`.
        unsafe {
            let _ = GdiFlush();
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let size = SIZE { cx: w, cy: h };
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
        self.surface = Some(surface);
        // SAFETY: our own window's timer.
        unsafe {
            if moving && !self.animating {
                SetTimer(Some(self.hwnd), TIMER_FRAME, 8, None);
            } else if !moving && self.animating {
                let _ = KillTimer(Some(self.hwnd), TIMER_FRAME);
            }
        }
        self.animating = moving;
    }

    fn ensure_labels(&mut self) {
        let scale = self.layout.scale;
        if self.labels.as_ref().is_some_and(|(s, l)| *s == scale && l.len() == self.monitors.len()) {
            return;
        }
        let fonts = Fonts::new(scale);
        let labels = self
            .monitors
            .iter()
            .enumerate()
            .map(|(i, m)| Labels {
                number: fonts.text(&(i + 1).to_string(), true),
                size: fonts.text(&format!("{} \u{00D7} {}", m.width, m.height), false),
                main: m.primary.then(|| fonts.tag("Main")),
            })
            .collect();
        self.labels = Some((scale, labels));
    }

    /// The buttons' widths at `scale`, their labels made for it.
    fn key_widths(&mut self, scale: f32) -> Vec<f32> {
        if self.key_labels.as_ref().is_none_or(|(s, _)| *s != scale) {
            let fonts = Fonts::new(scale);
            let toggle = |name: &str, on: bool| KeyLabel {
                name: fonts.text(name, true),
                caps: vec![fonts.tag(if on { "On" } else { "Off" })],
                on,
            };
            let sound = self.sound.map(|on| toggle("Sound", on));
            let pin = self.pin.map(|on| toggle("Stats", on));
            let labels = self
                .keys
                .iter()
                .map(|k| KeyLabel {
                    name: fonts.text(k.name(), true),
                    caps: k.keys().iter().map(|key| fonts.tag(key)).collect(),
                    on: false,
                })
                .chain(sound)
                .chain(pin)
                .chain((self.game == Some(false)).then(|| KeyLabel {
                    name: fonts.text("Game", true),
                    caps: vec![fonts.tag("F8 exits")],
                    on: false,
                }))
                .collect();
            self.key_labels = Some((scale, labels));
        }
        self.key_labels.as_ref().map_or_else(Vec::new, |(_, l)| l.iter().map(|k| k.width(scale)).collect())
    }

    /// The connection's line's width at `scale`, its label made for it;
    /// `None` without one.
    fn line_width(&mut self, scale: f32) -> Option<f32> {
        let signal = self.signal.as_ref()?;
        if self.line_label.as_ref().is_none_or(|(s, _)| *s != scale) {
            let fonts = Fonts::new(scale);
            let label =
                LineLabel { words: fonts.text(&signal.words, false), detail: fonts.text(&signal.detail, false) };
            self.line_label = Some((scale, label));
        }
        self.line_label.as_ref().map(|(_, l)| l.width(scale))
    }

    /// Paints the notch into `px` (premultiplied BGRA, the window's size):
    /// true while something still moves.
    fn paint(&mut self, px: &mut [u8], now: Instant) -> bool {
        px.fill(0);
        let l = self.layout.clone();
        let s = l.scale;
        let p = self.openness(now);
        // Without Windows' animations, it only fades.
        let fade = if self.animations { 1.0 } else { p };
        let mut moving = !self.open.done(now) || self.hovers.iter().any(|t| !t.done(now));
        moving |= self.step_tide(now);
        let shape = self.shape(p);
        let mut canvas = Canvas { px, width: l.width, height: l.height };

        if p < 0.05 {
            // Where the pointer opens it, all but invisible (Windows passes
            // the pointer through where nothing is drawn).
            let (hot, mid) = (HOT_W * s / 2.0, l.middle);
            canvas.fill_rect(mid - hot, 0.0, mid + hot, HOT_H * s, WHITE, 1.0 / 255.0);
        }
        // The notch grows into the panel; without Windows' animations the
        // one fades into the other.
        let backdrop = self.backdrop.as_ref();
        if self.animations {
            canvas.body(&shape, p, backdrop, 1.0, s);
        } else {
            if fade < 1.0 {
                canvas.body(&self.shape(0.0), 0.0, None, 1.0 - fade, s);
            }
            if fade > 0.0 {
                canvas.body(&shape, 1.0, backdrop, fade, s);
            }
        }

        if p > 0.25 && !l.cards.is_empty() {
            moving |= self.paint_cards(&mut canvas, &shape, p, fade, now);
        }
        if p > 0.25 && !l.keys.is_empty() {
            self.paint_keys(&mut canvas, &shape, p, fade, now);
        }
        if p > 0.25 && l.line.is_some() {
            self.paint_line(&mut canvas, &shape, p, fade);
        }
        moving
    }

    /// The connection's line: a signal meter, its quality in words, then
    /// its numbers, softer.
    fn paint_line(&mut self, canvas: &mut Canvas, shape: &Shape, p: f32, fade: f32) {
        let l = self.layout.clone();
        let s = l.scale;
        let (Some(line), Some(signal)) = (l.line, self.signal.as_ref()) else { return };
        let bars = signal.bars;
        if self.line_label.as_ref().is_none_or(|(at, _)| *at != s) {
            self.line_width(s);
        }
        let Some((_, label)) = self.line_label.take() else { return };
        let c = self.content(l.cards.len() + l.keys.len(), p, fade);
        if c > 0.0 {
            let y = line.y + self.settle(c, fade);
            let right = line.x + line.w;
            // The line's own width, in the middle of the room kept for it.
            let x0 = (line.x + (line.w - label.width(s)) / 2.0).round();
            let (bar_w, gap, most) = ((BAR_W * s).round(), (BAR_GAP * s).round(), BARS_H * s);
            let bottom = (y + (line.h + most) / 2.0).round();
            for i in 0..BARS {
                let h = (most * f32::from(i + 1) / f32::from(BARS)).round();
                let x = x0 + f32::from(i) * (bar_w + gap);
                let (color, alpha) = if i < bars { (INK, 1.0) } else { (WHITE, 0.18) };
                canvas.fill_box(shape, x, bottom - h, bar_w, h, 1.0 * s, color, alpha * c);
            }
            let middle = |t: &Text| (y + (line.h - t.height as f32) / 2.0).round();
            let x = x0 + meter_width(s) + (METER_GAP * s).round();
            canvas.text(shape, &label.words, x, middle(&label.words), INK, c, right);
            let x = x + label.words.width as f32 + (WORDS_GAP * s).round();
            canvas.text(shape, &label.detail, x, middle(&label.detail), INK_SOFT, c, right);
        }
        self.line_label = Some((s, label));
    }

    /// How far the content of spot `i` (cards, then shortcuts) has come
    /// in at openness `p`, `fade` at most: each a little after the last.
    fn content(&self, i: usize, p: f32, fade: f32) -> f32 {
        let start = 0.3 + 0.05 * i as f32;
        let t = ((p - start) / 0.55).clamp(0.0, 1.0);
        let t = if self.animations { Curve::Arrive.at(t) } else { 1.0 };
        t * fade
    }

    /// How far content `c` in, `fade` at most, still sits above its place.
    fn settle(&self, c: f32, fade: f32) -> f32 {
        if self.animations { -((1.0 - c / fade.max(0.001)) * SETTLE * self.layout.scale).round() } else { 0.0 }
    }

    /// The buttons: each shortcut's name and its keys as keycaps; the
    /// sound's and the stats' names, and On in the accent color or Off.
    fn paint_keys(&mut self, canvas: &mut Canvas, shape: &Shape, p: f32, fade: f32, now: Instant) {
        let l = self.layout.clone();
        let s = l.scale;
        let Some((_, labels)) = self.key_labels.take() else { return };
        for (k, (b, lab)) in l.keys.iter().zip(&labels).enumerate() {
            let i = l.cards.len() + k;
            let c = self.content(i, p, fade);
            if c <= 0.0 {
                continue;
            }
            let b = Button { y: b.y + self.settle(c, fade), ..*b };
            let hover = self.hovers.get(i).map_or(0.0, |t| t.value(now));
            let pressed = self.pressed == Some(i) && self.hover == Some(i);
            let r = KEY_RADIUS * s;
            let fill = if pressed { 0.03 } else { 0.06 + 0.06 * hover };
            canvas.fill_box(shape, b.x, b.y, b.w, b.h, r, WHITE, fill * c);
            canvas.stroke_box(shape, b.x, b.y, b.w, b.h, r, 1.0, WHITE, (0.10 + 0.20 * hover) * c, true);
            let middle = |t: &Text| (b.y + (b.h - t.height as f32) / 2.0).round();
            let right = b.x + b.w;
            let ink = if pressed { INK_SOFT } else { INK };
            canvas.text(shape, &lab.name, b.x + (KEY_PAD_X * s).round(), middle(&lab.name), ink, c, right);
            let gap = (KEYCAP_GAP * s).round();
            let caps = lab.caps.iter().map(|t| t.width as f32).sum::<f32>() + gap * (lab.caps.len() as f32 - 1.0);
            let mut x = (right - (KEY_PAD_X * s).round() - caps).round();
            let (tint, fill, edge, cap_ink) =
                if lab.on { (self.accent, 0.22, 0.55, INK) } else { (WHITE, 0.06, 0.16, INK_SOFT) };
            for cap in &lab.caps {
                let y = middle(cap);
                let (w, h) = (cap.width as f32, cap.height as f32);
                canvas.fill_box(shape, x, y, w, h, 4.0 * s, tint, fill * c);
                canvas.stroke_box(shape, x, y, w, h, 4.0 * s, 1.0, tint, edge * c, true);
                canvas.text(shape, cap, x, y, cap_ink, c, right);
                x += w + gap;
            }
        }
        self.key_labels = Some((s, labels));
    }

    fn paint_cards(&mut self, canvas: &mut Canvas, shape: &Shape, p: f32, fade: f32, now: Instant) -> bool {
        let l = self.layout.clone();
        let s = l.scale;
        let mut moving = !self.ring.done(now);
        let content = |i: usize| self.content(i, p, fade);
        let content: Vec<f32> = (0..l.cards.len()).map(content).collect();
        let content = |i: usize| content.get(i).copied().unwrap_or(0.0);
        let labels = self.labels.take();
        for (i, card) in l.cards.iter().enumerate() {
            let c = content(i);
            if c <= 0.0 {
                continue;
            }
            let card = Card { y: card.y + self.settle(c, fade), ..*card };
            let hover = self.hovers.get(i).map_or(0.0, |t| t.value(now));
            let lit = if i == self.showing { 1.0 } else { hover };
            let pressed = self.pressed == Some(i) && self.hover == Some(i);
            let brightness = (DIMMED + (1.0 - DIMMED) * lit) * if pressed { 0.88 } else { 1.0 };
            let thumb_alpha = self.thumbs.get(i).and_then(Option::as_ref).map(|t| {
                let a = (now.saturating_duration_since(t.came).as_secs_f32() / THUMB_FADE.as_secs_f32()).min(1.0);
                if a < 1.0 {
                    moving = true;
                }
                a
            });
            let fitted = self.fitted(i, card.w as u32, card.h as u32);
            canvas.thumbnail(shape, &card, THUMB_RADIUS * s, fitted, thumb_alpha.unwrap_or(0.0), brightness, c);
            // A hairline edge, brighter under the pointer.
            canvas.stroke_box(
                shape,
                card.x,
                card.y,
                card.w,
                card.h,
                THUMB_RADIUS * s,
                1.0,
                WHITE,
                (0.10 + 0.25 * hover) * c,
                true,
            );
            if let Some((_, labels)) = &labels
                && let Some(lab) = labels.get(i)
            {
                let row = card.y + card.h;
                let text_y = |t: &Text| (row + (LABEL_H * s - t.height as f32) / 2.0).round();
                let x = card.x + (2.0 * s).round();
                canvas.text(shape, &lab.number, x, text_y(&lab.number), INK, c, card.x + card.w);
                let mut right = card.x + card.w;
                if let Some(main) = &lab.main {
                    let tx = (right - main.width as f32).round();
                    let ty = text_y(main);
                    canvas.stroke_box(
                        shape,
                        tx,
                        ty,
                        main.width as f32,
                        main.height as f32,
                        4.0 * s,
                        1.0,
                        WHITE,
                        0.16 * c,
                        true,
                    );
                    canvas.text(shape, main, tx, ty, INK_SOFT, c, card.x + card.w);
                    right = tx - (6.0 * s).round();
                }
                let sx = (x + lab.number.width as f32 + (7.0 * s).round()).round();
                canvas.text(shape, &lab.size, sx, text_y(&lab.size), INK_SOFT, c, right);
            }
        }
        self.labels = labels;
        // The ring around the monitor showing, gliding between cards.
        let ring = self.ring.value(now).clamp(0.0, (l.cards.len() - 1) as f32);
        let (a, b) = (ring.floor() as usize, ring.ceil() as usize);
        let t = ring - ring.floor();
        if let (Some(ca), Some(cb)) = (l.cards.get(a), l.cards.get(b)) {
            let gap = 3.0 * s;
            let x = ca.x + (cb.x - ca.x) * t - gap;
            let w = ca.w + (cb.w - ca.w) * t + 2.0 * gap;
            let c = content(self.showing);
            let y = ca.y + self.settle(c, fade) - gap;
            let h = ca.h + 2.0 * gap;
            canvas.stroke_box(shape, x, y, w, h, (THUMB_RADIUS + 3.0) * s, 2.0 * s, self.accent, c, false);
        }
        moving
    }

    /// Monitor `i`'s thumbnail at `w` by `h`, letterboxed, made once.
    fn fitted(&mut self, i: usize, w: u32, h: u32) -> Option<&[[f32; 3]]> {
        let thumb = self.thumbs.get_mut(i)?.as_mut()?;
        if thumb.fitted.as_ref().is_none_or(|(size, _)| *size != (w, h)) {
            thumb.fitted = Some(((w, h), letterbox(&thumb.frame, w, h)));
        }
        thumb.fitted.as_ref().map(|(_, px)| px.as_slice())
    }
}

/// `frame` scaled to fit in `w` by `h`, keeping its shape, in the middle
/// of a dark box; colors 0 to 1.
fn letterbox(frame: &Frame, w: u32, h: u32) -> Vec<[f32; 3]> {
    let mut out = vec![LETTERBOX; w as usize * h as usize];
    if frame.width == 0 || frame.height == 0 || w == 0 || h == 0 {
        return out;
    }
    let scale = (w as f32 / frame.width as f32).min(h as f32 / frame.height as f32);
    let (fw, fh) = ((frame.width as f32 * scale).round() as u32, (frame.height as f32 * scale).round() as u32);
    let (ox, oy) = ((w - fw.min(w)) / 2, (h - fh.min(h)) / 2);
    let stride = frame.width as usize * 4;
    let at = |x: usize, y: usize| {
        let i = y * stride + x * 4;
        [frame.bgra[i + 2], frame.bgra[i + 1], frame.bgra[i]].map(|v| f32::from(v) / 255.0)
    };
    for y in 0..fh.min(h) {
        // Bilinear between the source pixels around each one's middle.
        let sy = ((y as f32 + 0.5) / scale - 0.5).clamp(0.0, (frame.height - 1) as f32);
        let (y0, ty) = (sy.floor() as usize, sy.fract());
        let y1 = (y0 + 1).min(frame.height as usize - 1);
        for x in 0..fw.min(w) {
            let sx = ((x as f32 + 0.5) / scale - 0.5).clamp(0.0, (frame.width - 1) as f32);
            let (x0, tx) = (sx.floor() as usize, sx.fract());
            let x1 = (x0 + 1).min(frame.width as usize - 1);
            let (a, b, c, d) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
            let mut px = [0.0; 3];
            for k in 0..3 {
                let top = a[k] + (b[k] - a[k]) * tx;
                let bottom = c[k] + (d[k] - c[k]) * tx;
                px[k] = top + (bottom - top) * ty;
            }
            out[(oy + y) as usize * w as usize + (ox + x) as usize] = px;
        }
    }
    out
}

/// The panel's outline: a box hanging from the top edge, rounded below,
/// joined to the edge by concave ears; at rest, with the tide on its
/// lower edge.
pub(super) struct Shape {
    middle: f32,
    w: f32,
    h: f32,
    radius: f32,
    ear: f32,
    tide: Option<Swell>,
}

/// A rise of the lower edge: where across, how high, how wide (a bell),
/// and how lit (0 to 1).
#[derive(Clone, Copy, Debug)]
struct Swell {
    x: f32,
    height: f32,
    width: f32,
    light: f32,
}

impl Shape {
    /// No outline at all: everything `width` by `height` is inside, for
    /// drawing on a window of its own.
    pub fn everywhere(width: i32, height: i32) -> Self {
        let (w, h) = (width as f32, height as f32);
        Shape { middle: w / 2.0, w: 4.0 * w + 4.0, h: 4.0 * h + 4.0, radius: 0.0, ear: 0.0, tide: None }
    }

    /// How far the lower edge has risen at `x`: a round dome, settling to
    /// nothing before the rounded corners, which stay as they are.
    fn sag(&self, x: f32) -> f32 {
        self.tide.map_or(0.0, |t| {
            let u = ((x - t.x) / t.width).clamp(-1.0, 1.0);
            let flat = self.w / 2.0 - self.radius - (x - self.middle).abs();
            let keep = (flat / (0.5 * t.width)).clamp(0.0, 1.0);
            t.height * (1.0 - u * u).powi(2) * keep * keep * (3.0 - 2.0 * keep)
        })
    }

    /// The lowest it reaches.
    fn bottom(&self) -> f32 {
        self.h + self.tide.map_or(0.0, |t| t.height)
    }

    /// Signed distance to the outline (ears aside): negative inside.
    fn distance(&self, x: f32, y: f32) -> f32 {
        rounded_box(x, y, self.middle, self.w, self.h + self.sag(x), self.radius)
    }

    /// How much of the pixel at `x`, `y` (its middle) is inside.
    fn coverage(&self, x: f32, y: f32) -> f32 {
        let body = (0.5 - self.distance(x, y)).clamp(0.0, 1.0);
        if body >= 1.0 || self.ear <= 0.0 || y > self.ear {
            return body;
        }
        let edge = (x - self.middle).abs() - self.w / 2.0;
        if edge < 0.0 || edge > self.ear {
            return body;
        }
        // Outside a circle centred at the ear's outer bottom corner.
        let d = ((edge - self.ear).powi(2) + (y - self.ear).powi(2)).sqrt();
        body.max((d - self.ear + 0.5).clamp(0.0, 1.0))
    }
}

/// Signed distance from `x`, `y` to a box `w` by `h` hanging from the top
/// edge, centred at `middle`, its bottom corners rounded by `r`: negative
/// inside.
fn rounded_box(x: f32, y: f32, middle: f32, w: f32, h: f32, r: f32) -> f32 {
    // The box reaches above the edge, so only its bottom corners show.
    let (cx, cy) = (middle, (h - r) / 2.0);
    let (hw, hh) = (w / 2.0, (h + r) / 2.0);
    rounded_rect(x - cx, y - cy, hw, hh, r)
}

/// Signed distance to a rectangle centred at 0, half-sizes `hw`, `hh`,
/// corners rounded by `r`.
fn rounded_rect(x: f32, y: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let r = r.min(hw).min(hh).max(0.0);
    let qx = x.abs() - hw + r;
    let qy = y.abs() - hh + r;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

/// The window's pixels, premultiplied BGRA.
pub(super) struct Canvas<'a> {
    pub px: &'a mut [u8],
    pub width: i32,
    pub height: i32,
}

impl Canvas<'_> {
    /// Rows and columns of pixels touching `x0..x1`, `y0..y1`.
    fn span(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> (std::ops::Range<i32>, std::ops::Range<i32>) {
        let xs = (x0.floor() as i32).max(0)..(x1.ceil() as i32).min(self.width);
        let ys = (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(self.height);
        (xs, ys)
    }

    /// Lays `color` at `alpha` over pixel `x`, `y`.
    fn blend(&mut self, x: i32, y: i32, color: [f32; 3], alpha: f32) {
        if alpha <= 0.0 {
            return;
        }
        let a = alpha.min(1.0);
        let i = (y * self.width + x) as usize * 4;
        let p = &mut self.px[i..i + 4];
        let keep = 1.0 - a;
        // BGRA.
        for (k, c) in [2, 1, 0].into_iter().enumerate() {
            p[k] = (color[c] * 255.0 * a + f32::from(p[k]) * keep).round().min(255.0) as u8;
        }
        p[3] = (255.0 * a + f32::from(p[3]) * keep).round().min(255.0) as u8;
    }

    fn fill_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: [f32; 3], alpha: f32) {
        let (xs, ys) = self.span(x0, y0, x1, y1);
        for y in ys {
            for x in xs.clone() {
                self.blend(x, y, color, alpha);
            }
        }
    }

    /// A rounded box filled with `color` at `alpha`, inside the panel.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_box(&mut self, shape: &Shape, x0: f32, y0: f32, w: f32, h: f32, r: f32, color: [f32; 3], alpha: f32) {
        if alpha <= 0.0 {
            return;
        }
        let (hw, hh) = (w / 2.0, h / 2.0);
        let (cx, cy) = (x0 + hw, y0 + hh);
        let (xs, ys) = self.span(x0, y0, x0 + w, y0 + h);
        for y in ys {
            for x in xs.clone() {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let cov = (0.5 - rounded_rect(fx - cx, fy - cy, hw, hh, r)).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(x, y, color, alpha * cov * shape.coverage(fx, fy));
                }
            }
        }
    }

    fn shadow(&mut self, shape: &Shape, dy: f32, blur: f32, alpha: f32) {
        let (middle, w) = (shape.middle, shape.w);
        let (xs, ys) = self.span(middle - w / 2.0 - blur, 0.0, middle + w / 2.0 + blur, shape.bottom() + dy + blur);
        for y in ys {
            for x in xs.clone() {
                let d = shape.distance(x as f32 + 0.5, y as f32 + 0.5 - dy);
                // Soft all the way out: a smoothstep, squared.
                let t = ((d + blur * 0.35) / blur).clamp(0.0, 1.0);
                let f = 1.0 - t * t * (3.0 - 2.0 * t);
                self.blend(x, y, [0.0; 3], alpha * f * f);
            }
        }
    }

    /// The panel: dark glass over the blurred `backdrop` (or plain dark
    /// without one), lit faintly from above, with a light edge.
    fn panel(&mut self, shape: &Shape, backdrop: Option<&Backdrop>, alpha: f32, edge: f32) {
        let half = shape.w / 2.0 + shape.ear;
        let (xs, ys) = self.span(shape.middle - half, 0.0, shape.middle + half, shape.bottom() + 1.0);
        for y in ys {
            for x in xs.clone() {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let cov = shape.coverage(fx, fy);
                if cov <= 0.0 {
                    continue;
                }
                let (color, a) = match backdrop {
                    Some(b) => {
                        let behind = b.at(fx, fy);
                        ([0, 1, 2].map(|k| behind[k] + (PANEL[k] - behind[k]) * TINT), alpha)
                    }
                    None => (PANEL, alpha * 0.94),
                };
                self.blend(x, y, color, a * cov);
                let sheen = 0.035 * (1.0 - fy / shape.h.max(1.0)).max(0.0);
                self.blend(x, y, WHITE, sheen * a * cov);
                // A faint light edge along the rounded bottom and sides.
                let d = shape.distance(fx, fy);
                let line = (1.0 - (d + 1.0).abs()).clamp(0.0, 1.0);
                if line > 0.0 && fy > shape.ear {
                    // Brighter where the tide rises.
                    let lit = shape.tide.map_or(0.0, |t| {
                        let u = ((fx - t.x) / t.width).clamp(-1.0, 1.0);
                        t.light * (1.0 - u * u).powi(2)
                    });
                    self.blend(x, y, WHITE, (edge + 0.30 * lit) * line * cov);
                }
            }
        }
    }

    /// The notch or panel at openness `p` (0 at rest), at `alpha`: its
    /// shadow, small and close at rest, and its glass.
    fn body(&mut self, shape: &Shape, p: f32, backdrop: Option<&Backdrop>, alpha: f32, scale: f32) {
        let lerp = |a: f32, b: f32| a + (b - a) * p;
        let (dy, blur, shade) = REST_SHADOW;
        let shadow = lerp(shade, SHADOW_ALPHA);
        self.shadow(shape, lerp(dy, SHADOW_Y) * scale, lerp(blur, SHADOW_BLUR) * scale, shadow * alpha);
        // The glass behind is only taken while open.
        let backdrop = backdrop.filter(|_| p > 0.0);
        self.panel(shape, backdrop, alpha, lerp(0.12, 0.08) * alpha);
    }

    #[allow(clippy::too_many_arguments)]
    fn thumbnail(
        &mut self,
        shape: &Shape,
        card: &Card,
        r: f32,
        fitted: Option<&[[f32; 3]]>,
        shown: f32,
        brightness: f32,
        alpha: f32,
    ) {
        let (xs, ys) = self.span(card.x, card.y, card.x + card.w, card.y + card.h);
        let (hw, hh) = (card.w / 2.0, card.h / 2.0);
        let (cx, cy) = (card.x + hw, card.y + hh);
        for y in ys {
            for x in xs.clone() {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let cov = (0.5 - rounded_rect(fx - cx, fy - cy, hw, hh, r)).clamp(0.0, 1.0);
                let a = cov * alpha * shape.coverage(fx, fy);
                if a <= 0.0 {
                    continue;
                }
                let v = ((fy - card.y) / card.h).clamp(0.0, 1.0);
                let mut color = [0.0; 3];
                for k in 0..3 {
                    color[k] = PLACEHOLDER_TOP[k] + (PLACEHOLDER_BOTTOM[k] - PLACEHOLDER_TOP[k]) * v;
                }
                if let Some(px) = fitted {
                    let (tx, ty) = ((fx - card.x) as usize, (fy - card.y) as usize);
                    if let Some(t) = px.get(ty * card.w as usize + tx) {
                        for k in 0..3 {
                            color[k] += (t[k] * brightness - color[k]) * shown;
                        }
                    }
                }
                self.blend(x, y, color, a);
            }
        }
    }

    /// A line `width` wide along the inside (or, with `inside` false, the
    /// middle) of a rounded box's edge.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_box(
        &mut self,
        shape: &Shape,
        x0: f32,
        y0: f32,
        w: f32,
        h: f32,
        r: f32,
        width: f32,
        color: [f32; 3],
        alpha: f32,
        inside: bool,
    ) {
        if alpha <= 0.0 {
            return;
        }
        let (hw, hh) = (w / 2.0, h / 2.0);
        let (cx, cy) = (x0 + hw, y0 + hh);
        let pad = width + 1.0;
        let (xs, ys) = self.span(x0 - pad, y0 - pad, x0 + w + pad, y0 + h + pad);
        let centre = if inside { -width / 2.0 } else { 0.0 };
        for y in ys {
            for x in xs.clone() {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let d = rounded_rect(fx - cx, fy - cy, hw, hh, r);
                let cov = (width / 2.0 + 0.5 - (d - centre).abs()).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(x, y, color, alpha * cov * shape.coverage(fx, fy));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text(&mut self, shape: &Shape, text: &Text, x0: f32, y0: f32, color: [f32; 3], alpha: f32, right: f32) {
        let (x0, y0) = (x0 as i32, y0 as i32);
        let last = (right as i32).min(self.width);
        for ty in 0..text.height {
            let y = y0 + ty;
            if y < 0 || y >= self.height {
                continue;
            }
            for tx in 0..text.width {
                let x = x0 + tx;
                if x < 0 || x >= last {
                    continue;
                }
                let cov = f32::from(text.coverage[(ty * text.width + tx) as usize]) / 255.0;
                if cov > 0.0 {
                    let a = alpha * cov * shape.coverage(x as f32 + 0.5, y as f32 + 0.5);
                    self.blend(x, y, color, a);
                }
            }
        }
    }
}

/// The picture behind the notch, taken smaller and blurred, for the
/// panel's glass.
struct Backdrop {
    width: i32,
    height: i32,
    px: Vec<[f32; 3]>,
}

impl Backdrop {
    /// What is on the screen under a window `width` by `height` at `at`;
    /// layered windows, the notch among them, are left out.
    fn take(at: POINT, width: i32, height: i32) -> Option<Self> {
        let (w, h) = ((width + BACKDROP_DOWN - 1) / BACKDROP_DOWN, (height + BACKDROP_DOWN - 1) / BACKDROP_DOWN);
        let mut small = Surface::new(w.max(1), h.max(1)).ok()?;
        // SAFETY: the screen's DC, released below, into our own DIB.
        let ok = unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return None;
            }
            SetStretchBltMode(small.dc, HALFTONE);
            let _ = SetBrushOrgEx(small.dc, 0, 0, None);
            let (sw, sh) = (w * BACKDROP_DOWN, h * BACKDROP_DOWN);
            let ok = StretchBlt(small.dc, 0, 0, w, h, Some(screen), at.x, at.y, sw, sh, SRCCOPY).as_bool();
            ReleaseDC(None, screen);
            let _ = GdiFlush();
            ok
        };
        if !ok {
            return None;
        }
        let px = small
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| [p[2], p[1], p[0]].map(|v| f32::from(v) / 255.0))
            .collect();
        let mut b = Backdrop { width: w, height: h, px };
        // Three box blurs: close to a gaussian.
        for _ in 0..3 {
            b.blur(3);
        }
        Some(b)
    }

    /// A box blur `r` pixels each way, across then down.
    fn blur(&mut self, r: i32) {
        let (w, h) = (self.width, self.height);
        let mut out = self.px.clone();
        for (along, across, step_along, step_across) in [(w, h, 1, w), (h, w, w, 1)] {
            for line in 0..across {
                for i in 0..along {
                    let mut sum = [0.0f32; 3];
                    for k in -r..=r {
                        let j = (i + k).clamp(0, along - 1);
                        let p = self.px[(line * step_across + j * step_along) as usize];
                        for c in 0..3 {
                            sum[c] += p[c];
                        }
                    }
                    out[(line * step_across + i * step_along) as usize] = sum.map(|v| v / (2 * r + 1) as f32);
                }
            }
            std::mem::swap(&mut self.px, &mut out);
        }
    }

    /// The blurred color at window pixel `x`, `y`.
    fn at(&self, x: f32, y: f32) -> [f32; 3] {
        let d = BACKDROP_DOWN as f32;
        let sx = (x / d - 0.5).clamp(0.0, (self.width - 1) as f32);
        let sy = (y / d - 0.5).clamp(0.0, (self.height - 1) as f32);
        let (x0, y0) = (sx as i32, sy as i32);
        let (x1, y1) = ((x0 + 1).min(self.width - 1), (y0 + 1).min(self.height - 1));
        let (tx, ty) = (sx.fract(), sy.fract());
        let p = |x: i32, y: i32| self.px[(y * self.width + x) as usize];
        let (a, b, c, e) = (p(x0, y0), p(x1, y0), p(x0, y1), p(x1, y1));
        let mut out = [0.0; 3];
        for k in 0..3 {
            let top = a[k] + (b[k] - a[k]) * tx;
            let bottom = c[k] + (e[k] - c[k]) * tx;
            out[k] = top + (bottom - top) * ty;
        }
        out
    }
}

/// The fonts of the labels, at one scale.
struct Fonts {
    scale: f32,
    face: Vec<u16>,
}

impl Fonts {
    fn new(scale: f32) -> Self {
        Fonts { scale, face: ui_face() }
    }

    fn text(&self, text: &str, bold: bool) -> Text {
        render_text(text, &self.face, 12.0 * self.scale, bold, 0)
    }

    /// Small text with room around it, for a tag.
    fn tag(&self, text: &str) -> Text {
        render_text(text, &self.face, 10.5 * self.scale, true, (5.0 * self.scale).round() as i32)
    }
}

/// Windows 11's own interface font, or Windows 10's.
pub(super) fn ui_face() -> Vec<u16> {
    let wanted: Vec<u16> = "Segoe UI Variable Text".encode_utf16().chain([0]).collect();
    // SAFETY: a font made, selected, asked its name and deleted.
    let found = unsafe {
        let dc = CreateCompatibleDC(None);
        let font = make_font(&wanted, 12, false);
        let old = SelectObject(dc, HGDIOBJ(font.0));
        let mut name = [0u16; 64];
        let n = GetTextFaceW(dc, Some(&mut name));
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteDC(dc);
        String::from_utf16_lossy(&name[..(n.max(1) - 1) as usize])
    };
    let face = if found.eq_ignore_ascii_case("Segoe UI Variable Text") { found } else { "Segoe UI".into() };
    face.encode_utf16().chain([0]).collect()
}

fn make_font(face: &[u16], px: i32, bold: bool) -> HFONT {
    // SAFETY: `face` ends with a zero.
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            DEFAULT_PITCH.0 as u32,
            PCWSTR(face.as_ptr()),
        )
    }
}

/// Draws `text` white on black with GDI's smoothing and keeps how much
/// each pixel is covered, `pad` pixels of room left and right.
pub(super) fn render_text(text: &str, face: &[u16], px: f32, bold: bool, pad: i32) -> Text {
    let wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: GDI objects made, used and deleted here.
    unsafe {
        let dc = CreateCompatibleDC(None);
        let font = make_font(face, px.round() as i32, bold);
        let old_font = SelectObject(dc, HGDIOBJ(font.0));
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &wide, &mut size);
        let (width, height) = (size.cx.max(1) + 2 * pad, size.cy.max(1));
        let mut coverage = vec![0u8; (width * height) as usize];
        if let Ok(mut surface) = Surface::with_dc(dc, width, height) {
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0x00FF_FFFF));
            let _ = TextOutW(dc, pad, 0, &wide);
            let _ = GdiFlush();
            for (c, p) in coverage.iter_mut().zip(surface.pixels().as_chunks::<4>().0) {
                *c = p[1];
            }
            surface.release();
        }
        SelectObject(dc, old_font);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteDC(dc);
        Text { width, height, coverage }
    }
}

/// A DIB the notch is painted into, selected into a memory DC.
pub(super) struct Surface {
    pub dc: HDC,
    owns_dc: bool,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    pub width: i32,
    pub height: i32,
}

impl Surface {
    pub fn new(width: i32, height: i32) -> windows::core::Result<Self> {
        // SAFETY: a memory DC of our own.
        let dc = unsafe { CreateCompatibleDC(None) };
        match Self::with_dc(dc, width, height) {
            Ok(mut s) => {
                s.owns_dc = true;
                Ok(s)
            }
            Err(e) => {
                // SAFETY: the DC made above.
                unsafe {
                    let _ = DeleteDC(dc);
                }
                Err(e)
            }
        }
    }

    fn with_dc(dc: HDC, width: i32, height: i32) -> windows::core::Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Negative: rows top to bottom.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: a DIB section selected into `dc`; it starts zeroed.
        unsafe {
            let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            Ok(Surface { dc, owns_dc: false, bitmap, old, bits: bits.cast(), width, height })
        }
    }

    pub fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the DIB holds `width * height` pixels while it lives.
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.width as usize * self.height as usize * 4) }
    }

    /// Deletes the DIB now, leaving a borrowed DC as it was.
    fn release(&mut self) {
        if self.bitmap.is_invalid() {
            return;
        }
        // SAFETY: undoes `with_dc`.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
        }
        self.bitmap = HBITMAP::default();
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.release();
        if self.owns_dc {
            // SAFETY: our own memory DC.
            unsafe {
                let _ = DeleteDC(self.dc);
            }
        }
    }
}

/// Whether Windows animates its own windows (Settings, Accessibility,
/// Visual effects, Animation effects).
pub(super) fn animations_on() -> bool {
    let mut on = windows::core::BOOL(1);
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL.
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut on).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    on.as_bool()
}

/// The person's accent color, in the light shade Windows uses on dark
/// surfaces.
fn accent_color() -> [f32; 3] {
    let mut palette = [0u8; 32];
    let mut len = palette.len() as u32;
    // SAFETY: reads at most `len` bytes into `palette`.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent"),
            w!("AccentPalette"),
            RRF_RT_REG_BINARY,
            None,
            Some(palette.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    // Eight colors, lightest first; the second is "light 2".
    if read.is_ok() && len >= 8 { rgb(palette[4], palette[5], palette[6]) } else { DEFAULT_ACCENT }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitors() -> Vec<Monitor> {
        vec![
            Monitor { width: 2880, height: 1800, primary: true, place: Some((0, 0)) },
            Monitor { width: 1920, height: 1080, primary: false, place: Some((2880, 0)) },
        ]
    }

    #[test]
    fn a_surface_that_cannot_be_made_leaves_nothing_behind() {
        let before = crate::win32::capture::gdi_objects();
        for _ in 0..500 {
            assert!(Surface::new(0, 0).is_err());
        }
        // Other tests draw meanwhile.
        assert!(crate::win32::capture::gdi_objects() < before + 250);
    }

    #[test]
    fn cards_take_their_monitors_shape_and_fit_the_screen() {
        let l = Layout::new(&monitors(), &[], None, 1.0, 1920.0);
        assert_eq!(l.cards.len(), 2);
        assert_eq!((l.cards[0].w, l.cards[0].h), (147.0, 92.0));
        assert_eq!(l.cards[1].w, 164.0);
        assert_eq!(l.cards[1].x - (l.cards[0].x + l.cards[0].w), GAP);
        assert_eq!(l.panel_w, 147.0 + 164.0 + GAP + 2.0 * PAD_X);
        // Centred in the window.
        assert!((l.cards[0].x - (l.middle - l.panel_w / 2.0 + PAD_X)).abs() <= 1.0);
        // At 150% everything is half again as big.
        let big = Layout::new(&monitors(), &[], None, 1.5, 2880.0);
        assert_eq!(big.cards[0].h, 138.0);
        assert_eq!(big.thumbnail_size(), (245, 138));
        // Eight monitors on a small screen still fit.
        let many = Layout::new(&[monitors()[1]; 8], &[], None, 1.0, 1024.0);
        assert!(many.width <= 1024, "{}", many.width);
    }

    #[test]
    fn shortcuts_sit_in_a_row_under_the_cards_or_alone() {
        let l = Layout::new(&monitors(), &[150.0, 90.0], None, 1.0, 1920.0);
        let (card, a, b) = (l.cards[0], l.keys[0], l.keys[1]);
        assert!(a.y >= card.y + card.h + LABEL_H, "{a:?} over {card:?}");
        assert_eq!((a.y, a.h, b.x - (a.x + a.w)), (b.y, KEY_H, GAP));
        assert_eq!(l.panel_h, a.y + KEY_H + KEYS_BOTTOM);
        // Both rows in the middle of the panel.
        assert!(((a.x + b.x + b.w) / 2.0 - l.middle).abs() <= 1.0);
        // A row wider than the cards widens the panel.
        let wide = Layout::new(&monitors(), &[400.0, 300.0], None, 1.0, 1920.0);
        assert_eq!(wide.panel_w, 400.0 + 300.0 + GAP + 2.0 * PAD_X);
        // With one monitor, only the shortcuts.
        let alone = Layout::new(&[], &[150.0, 90.0], None, 1.0, 1920.0);
        assert!(alone.cards.is_empty());
        assert_eq!(alone.keys[0].y, PAD_TOP);
        assert_eq!(alone.panel_h, PAD_TOP + KEY_H + KEYS_BOTTOM);
    }

    #[test]
    fn game_and_exit_hint_stay_on_screen_on_small_displays() {
        let widths = [177.0, 221.0, 112.0, 97.0, 89.0, 121.0];
        let layout = Layout::new(&monitors(), &widths, Some(320.0), 1.0, 800.0);
        assert!(layout.width <= 800);
        assert_eq!(layout.keys.len(), widths.len());
        let game = *layout.keys.last().unwrap();
        assert!(game.y >= layout.keys[0].y + KEY_H);
        assert!(game.x + game.w <= layout.width as f32);
        assert!(layout.line.unwrap().y > game.y + game.h);
    }

    #[test]
    fn the_connection_goes_at_the_bottom() {
        let l = Layout::new(&monitors(), &[150.0, 90.0], Some(260.0), 1.0, 1920.0);
        let (key, line) = (l.keys[0], l.line.unwrap());
        assert_eq!(line.y, key.y + KEY_H + LINE_TOP);
        assert_eq!(l.panel_h, line.y + LINE_H + LINE_BOTTOM);
        assert!(((line.x + line.w / 2.0) - l.middle).abs() <= 1.0);
        // Wider than the rest, it widens the panel.
        let wide = Layout::new(&[], &[150.0], Some(400.0), 1.0, 1920.0);
        assert_eq!(wide.panel_w, 400.0 + 2.0 * PAD_X);
        // Alone, at the top.
        let alone = Layout::new(&[], &[], Some(200.0), 1.0, 1920.0);
        assert_eq!(alone.line.unwrap().y, PAD_TOP);
    }

    #[test]
    fn curves_start_at_zero_and_end_at_one() {
        for c in [Curve::Arrive, Curve::Leave, Curve::Linear] {
            assert!(c.at(0.0).abs() < 1e-3 && (c.at(1.0) - 1.0).abs() < 1e-3);
        }
        // Arriving things cover most of the way early.
        assert!(Curve::Arrive.at(0.3) > 0.75);
    }

    #[test]
    fn the_shape_hangs_from_the_top_with_ears() {
        let shape = Shape { middle: 100.0, w: 80.0, h: 40.0, radius: 10.0, ear: 8.0, tide: None };
        assert_eq!(shape.coverage(100.0, 20.0), 1.0);
        // Square at the top, rounded at the bottom.
        assert_eq!(shape.coverage(60.5, 0.5), 1.0);
        assert_eq!(shape.coverage(60.5, 39.5), 0.0);
        // The ears: filled near the edge, hollow under their curve.
        assert_eq!(shape.coverage(59.5, 0.5), 1.0);
        assert_eq!(shape.coverage(53.5, 6.5), 0.0);
        assert_eq!(shape.coverage(40.0, 0.5), 0.0);
    }

    #[test]
    fn the_tide_rises_toward_the_pointer_but_never_past_it() {
        let (middle, scale) = (300.0, 1.0);
        let (left, right, bottom) = notch_rect(middle, scale);
        assert_eq!(right - left, NOTCH_W);
        // Felt right under it, fully; off past its reach, not at all.
        assert_eq!(pull_at(middle, scale, middle, bottom), 1.0);
        assert_eq!(pull_at(middle, scale, right + REACH_X + 1.0, bottom), 0.0);
        assert_eq!(pull_at(middle, scale, middle, bottom + REACH_Y + 1.0), 0.0);
        assert!(pull_at(middle, scale, middle, bottom + REACH_Y / 2.0) < 0.3);
        // The nearer, the higher, up to a best distance; closer than that
        // it draws back ahead of the pointer, and never reaches it.
        let at = |below: f32| tide_goal(pull_at(middle, scale, middle, bottom + below), below, scale);
        let heights: Vec<f32> = (0..60).map(|b| at(b as f32)).collect();
        let best = heights.iter().cloned().fold(0.0, f32::max);
        assert!(best > TIDE * 0.7, "it hardly rises: {best}");
        let peak = heights.iter().position(|&h| h == best).unwrap();
        assert!((6..20).contains(&peak), "best {peak} px under");
        for (below, h) in heights.iter().enumerate() {
            assert!(*h <= (below as f32 - CLEARANCE).max(0.0), "{h} past a pointer {below} under");
        }
        assert_eq!(at(0.0), 0.0);
        assert_eq!(tide_goal(1.0, -5.0, scale), 0.0);
        // It rises under the pointer, kept off the rounded corners.
        assert!(tide_x(middle, scale, middle + 500.0) < right - NOTCH_RADIUS);
        assert_eq!(tide_x(middle, scale, middle + 3.0), middle + 3.0);
        // The shape follows: filled down to the tide under it, not beyond,
        // and unchanged away from it.
        let tide = Swell { x: 303.0, height: 5.0, width: TIDE_W, light: 1.0 };
        let shape = Shape { middle, w: NOTCH_W, h: bottom, radius: NOTCH_RADIUS, ear: NOTCH_EAR, tide: Some(tide) };
        assert_eq!(shape.coverage(303.0, bottom + 4.0), 1.0);
        assert_eq!(shape.coverage(303.0, bottom + 6.0), 0.0);
        assert_eq!(shape.coverage(left + 5.0, bottom + 2.0), 0.0);
        // Springs get there and stop; the rise swings a touch over.
        let mut spring = Spring::still(0.0);
        let (mut steps, mut over) = (0, false);
        while spring.step(1.0, 1.0 / 120.0, TIDE_SPRING) {
            over |= spring.at > 1.02;
            steps += 1;
            assert!(steps < 400, "a spring that never settles");
        }
        assert!(over);
        assert_eq!(spring.at, 1.0);
    }

    /// Paints the notch at rest, with a pointer near it, half open
    /// and open, over a made-up picture of the other computer, with labels
    /// and fake thumbnails, into raw BGRA files in `target` for a look:
    /// `cargo test -p otherdesk-platform -- --ignored notch_pictures`,
    /// then e.g. `ffmpeg -f rawvideo -pix_fmt bgra -s WxH -i f.raw f.png`.
    #[test]
    #[ignore]
    fn notch_pictures() {
        let hooks = Hooks {
            pick: Box::new(|_| {}),
            thumbnails: Box::new(|_| {}),
            shortcut: Box::new(|_| {}),
            sound: Box::new(|_| {}),
            pin: Box::new(|_| {}),
            game: Box::new(|| {}),
        };
        let mut s = State::new(HWND::default(), HWND::default(), hooks);
        s.monitors = monitors();
        s.thumbs = vec![None, None];
        // The second monitor and the Lock button under the pointer.
        s.hovers = [0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0].map(Tween::still).to_vec();
        s.hover = Some(1);
        s.picking = true;
        s.keys = Shortcut::ALL.to_vec();
        s.sound = Some(true);
        s.pin = Some(false);
        s.game = Some(false);
        s.signal = Some(Signal {
            bars: 4,
            words: "Excellent connection".into(),
            detail: "3 ms \u{00B7} 18.4 Mbit/s \u{00B7} 60 fps".into(),
        });
        s.wanted = true;
        s.animations = true;
        for scale in [1.0, 1.5] {
            let keys = s.key_widths(scale);
            let line = s.line_width(scale);
            s.layout = Layout::new(&s.monitors, &keys, line, scale, 1280.0);
            s.labels = None;
            s.ensure_labels();
            for (i, m) in s.monitors.clone().iter().enumerate() {
                let mut f = Frame::new(u32::from(m.width) / 10, u32::from(m.height) / 10);
                for (n, p) in f.bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let (x, y) = (n as u32 % f.width, n as u32 / f.width);
                    *p = [(x * 255 / f.width) as u8, (y * 255 / f.height) as u8, if i == 0 { 200 } else { 60 }, 255];
                }
                s.thumbs[i] = Some(Thumb { frame: f, came: Instant::now() - THUMB_FADE, fitted: None });
            }
            let (w, h) = (s.layout.width, s.layout.height);
            // The other computer: a dark wallpaper on the left, a light
            // window on the right with a blue bar and some lines.
            let behind: Vec<[f32; 3]> = (0..w * h)
                .map(|n| {
                    let (x, y) = (n % w, n / w);
                    if x < w * 11 / 20 {
                        let t = y as f32 / h as f32;
                        [0.10 + 0.15 * t, 0.16 + 0.10 * t, 0.30 - 0.05 * t]
                    } else if y < (28.0 * scale) as i32 {
                        [0.16, 0.40, 0.85]
                    } else if (y / (14.0 * scale) as i32) % 3 == 0 && x % 90 < 70 {
                        [0.55, 0.57, 0.60]
                    } else {
                        [0.96, 0.96, 0.97]
                    }
                })
                .collect();
            let mut backdrop = Backdrop {
                width: (w + BACKDROP_DOWN - 1) / BACKDROP_DOWN,
                height: (h + BACKDROP_DOWN - 1) / BACKDROP_DOWN,
                px: Vec::new(),
            };
            backdrop.px = (0..backdrop.width * backdrop.height)
                .map(|n| {
                    let (x, y) = ((n % backdrop.width) * BACKDROP_DOWN, (n / backdrop.width) * BACKDROP_DOWN);
                    behind[(y.min(h - 1) * w + x.min(w - 1)) as usize]
                })
                .collect();
            for _ in 0..3 {
                backdrop.blur(3);
            }
            s.backdrop = Some(backdrop);
            let mid = s.layout.middle;
            let (_, _, bottom) = notch_rect(mid, scale);
            // (name, openness, pointer across and under the notch at 100%)
            let states = [
                ("rest", 0.0, 0.0, 200.0),
                ("far", 0.0, 4.0, 35.0),
                ("best", 0.0, 4.0, 11.0),
                ("dive", 0.0, 4.0, 4.0),
                ("side", 0.0, 34.0, 12.0),
                ("half", 0.5, 0.0, 200.0),
                ("open", 1.0, 0.0, 200.0),
            ];
            for (name, p, across, under) in states {
                s.open = Tween::still(p);
                s.pointer_x = mid + across * scale;
                s.pointer_y = bottom + under * scale;
                s.pull = pull_at(mid, scale, s.pointer_x, s.pointer_y);
                s.tide = Tide {
                    x: Spring::still(tide_x(mid, scale, s.pointer_x)),
                    height: Spring::still(tide_goal(s.pull, under * scale, scale)),
                };
                s.stepped = Instant::now();
                let mut px = vec![0u8; (w * h * 4) as usize];
                s.paint(&mut px, Instant::now());
                let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/notch");
                std::fs::create_dir_all(&dir).unwrap();
                // The notch close up, over dark and over light.
                let (cw, ch) = ((96.0 * scale) as i32, (26.0 * scale) as i32);
                let cx0 = (mid - cw as f32 / 2.0) as i32;
                let mut crop = Vec::new();
                for under in [[0.11, 0.15, 0.27], [0.95, 0.95, 0.96]] {
                    for y in 0..ch {
                        for x in cx0..cx0 + cw {
                            let q = &px[((y * w + x) * 4) as usize..][..4];
                            let a = f32::from(q[3]) / 255.0;
                            for c in [2, 1, 0] {
                                crop.push((f32::from(q[2 - c]) + under[c] * 255.0 * (1.0 - a)).round().min(255.0) as u8);
                            }
                            crop.push(255);
                        }
                    }
                }
                std::fs::write(dir.join(format!("close-{name}-{scale}-{cw}x{}.raw", ch * 2)), &crop).unwrap();
                // Over the picture, as Windows would show it.
                for (q, b) in px.as_chunks_mut::<4>().0.iter_mut().zip(&behind) {
                    let a = f32::from(q[3]) / 255.0;
                    for (k, c) in [2, 1, 0].into_iter().enumerate() {
                        q[k] = (f32::from(q[k]) + b[c] * 255.0 * (1.0 - a)).round().min(255.0) as u8;
                    }
                    q[3] = 255;
                }
                std::fs::write(dir.join(format!("{name}-{scale}-{w}x{h}.raw")), &px).unwrap();
            }
        }
    }
}
