//! The notch: a sliver of glass floating, still, under the top middle of a
//! viewer window. When the pointer comes right by it, the glass behaves
//! like a film of water: it swells a little under the pointer and a drop
//! gathers there, hanging from a fine neck and leaning toward the pointer,
//! lit by it; let go, it draws back and a ripple runs along the edge. When
//! the pointer rests on it, it grows into a frosted panel
//! with a live thumbnail of each of the other computer's monitors, and
//! clicking one shows it. It is drawn here, in software, into a window with
//! per-pixel alpha (rounded corners, a soft shadow, springs and eased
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
use crate::screen::{Frame, Monitor};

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
/// The handle: a sliver of glass just under the top edge. It never moves.
const HANDLE_W: f32 = 36.0;
const HANDLE_H: f32 = 3.0;
const HANDLE_Y: f32 = 4.0;
/// How far off the pointer is felt, across and down: only close by.
const REACH_X: f32 = 90.0;
const REACH_Y: f32 = 60.0;
/// The water the pointer draws from the handle's lower edge (pixels at
/// 100%): the edge swells this much, this wide, under the pointer; the
/// drop's neck and body radii (first sign to fully drawn), how far its
/// middle hangs below the edge, how softly it joins (surface tension), and
/// how far it leans toward a pointer off to a side (radians).
const SWELL: f32 = 0.9;
const SWELL_W: f32 = 7.0;
const NECK: f32 = 0.85;
const DROP_R: (f32, f32) = (0.8, 2.1);
const DROP_FALL: f32 = 2.9;
const DROP_JOIN: f32 = 2.6;
const LEAN_MOST: f32 = 0.6;
/// The ripple that runs along the edge when the drop is let go: its
/// height, wavelength, how often it beats, how far it carries, how long;
/// and how fast the gleam it sends along the glass travels.
const RIPPLE_H: f32 = 0.35;
const RIPPLE_L: f32 = 11.0;
const RIPPLE_HZ: f32 = 4.0;
const RIPPLE_REACH: f32 = 14.0;
const GLEAM_SPEED: f32 = 38.0;
const RIPPLE_LIFE: Duration = Duration::from_millis(800);
/// Springs (stiffness, damping). The drop swells like jelly, well under
/// critical, and draws back quicker; it slides, leans and its light
/// follows the pointer smoothly.
const SWELL_SPRING: (f32, f32) = (170.0, 13.0);
const RETRACT_SPRING: (f32, f32) = (320.0, 24.0);
const SLIDE_SPRING: (f32, f32) = (220.0, 26.0);
/// Where the pointer opens the handle: wider and taller than it looks.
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
/// The concave curves joining the panel to the screen's edge.
const EAR: f32 = 10.0;
const SHADOW_BLUR: f32 = 30.0;
const SHADOW_Y: f32 = 10.0;
const SHADOW_ALPHA: f32 = 0.5;
/// Room around the panel for its shadow.
const MARGIN: f32 = 32.0;
const SETTLE: f32 = 6.0;

const PANEL: [f32; 3] = rgb(0x12, 0x12, 0x14);
/// Over the blurred picture behind it, the panel is this much tint.
const TINT: f32 = 0.76;
/// The picture behind the panel is kept this many times smaller.
const BACKDROP_DOWN: i32 = 4;
const PLACEHOLDER_TOP: [f32; 3] = rgb(0x22, 0x22, 0x27);
const PLACEHOLDER_BOTTOM: [f32; 3] = rgb(0x18, 0x18, 0x1C);
const LETTERBOX: [f32; 3] = rgb(0x0B, 0x0B, 0x0D);
const INK: [f32; 3] = rgb(0xF4, 0xF4, 0xF6);
const INK_SOFT: [f32; 3] = rgb(0xA1, 0xA1, 0xAA);
const WHITE: [f32; 3] = [1.0, 1.0, 1.0];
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
    /// hides the notch (one monitor, or no one to tell the choice to).
    pub fn set_monitors(&self, monitors: Vec<Monitor>, showing: usize, wanted: bool) {
        with(|s| s.set_monitors(monitors, showing, wanted));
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

/// The water on the handle: where the drop hangs, how drawn it is (0 to
/// about 1, over a little as it swells), where it leans, where the
/// pointer's light falls, and a ripple running after a let-go.
#[derive(Clone, Copy, Debug)]
struct Handle {
    drop_x: Spring,
    pull: Spring,
    lean: Spring,
    light: Spring,
    ripple: Option<Ripple>,
}

impl Handle {
    fn still(x: f32) -> Self {
        Handle {
            drop_x: Spring::still(x),
            pull: Spring::still(0.0),
            lean: Spring::still(0.0),
            light: Spring::still(x),
            ripple: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Ripple {
    x: f32,
    start: Instant,
    height: f32,
}

/// A drop hanging `from` a point on the glass, `toward` a direction (a
/// unit vector), `length` long from there to its body's middle, its
/// `neck` and `body` radii.
struct Teardrop {
    from: (f32, f32),
    toward: (f32, f32),
    length: f32,
    neck: f32,
    body: f32,
}

/// The handle as drawn in one frame: a sliver of glass with water on it.
/// Window pixels; `scale` is 1 at 100%.
#[derive(Clone, Copy, Debug)]
struct Liquid {
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    /// Where the drop hangs from, how drawn (0 for none), its lean.
    x: f32,
    pull: f32,
    lean: f32,
    /// Where the pointer's light falls along it, and how lit it is.
    light: f32,
    glow: f32,
    /// A ripple: where from, how long ago (seconds), how high.
    ripple: Option<(f32, f32, f32)>,
    scale: f32,
}

impl Liquid {
    /// How far the lower edge sinks at `x`: swollen under the drop,
    /// rippling after a let-go.
    fn sag(&self, x: f32) -> f32 {
        let s = self.scale;
        let swell = SWELL * s * self.pull.min(1.2) * (-((x - self.x) / (SWELL_W * s)).powi(2)).exp();
        let ripple = self.ripple.map_or(0.0, |(x0, age, height)| {
            let far = (x - x0).abs();
            let wave = (std::f32::consts::TAU * (far / (RIPPLE_L * s) - age * RIPPLE_HZ)).sin();
            let life = (1.0 - age / RIPPLE_LIFE.as_secs_f32()).clamp(0.0, 1.0);
            RIPPLE_H * s * height * wave * life * life * (-far / (RIPPLE_REACH * s)).exp()
        });
        swell + ripple
    }

    /// How much of the let-go's gleam is at `x`: a band of light running
    /// outward along the glass, fading.
    fn gleam(&self, x: f32) -> f32 {
        self.ripple.map_or(0.0, |(x0, age, height)| {
            let s = self.scale;
            let front = GLEAM_SPEED * s * age;
            let life = (1.0 - age / RIPPLE_LIFE.as_secs_f32()).clamp(0.0, 1.0);
            height.min(1.0) * life * (-(((x - x0).abs() - front) / (3.5 * s)).powi(2)).exp()
        })
    }

    /// The drop; none while it is barely drawn.
    fn drop(&self) -> Option<Teardrop> {
        if self.pull < 0.02 {
            return None;
        }
        let s = self.scale;
        let p = self.pull.min(1.25);
        let u = (self.lean.sin(), self.lean.cos());
        let from = (self.x, self.bottom + self.sag(self.x) - 0.6 * s);
        let neck = NECK * s * (0.6 + 0.4 * p.min(1.0));
        let body = (DROP_R.0 + (DROP_R.1 - DROP_R.0) * p.min(1.0)) * s;
        let length = (DROP_FALL * s * p).max((body - neck).abs() + 0.05);
        Some(Teardrop { from, toward: u, length, neck, body })
    }

    /// The middle of the drop's body and its radius.
    fn drop_body(&self) -> Option<((f32, f32), f32)> {
        self.drop().map(|d| ((d.from.0 + d.toward.0 * d.length, d.from.1 + d.toward.1 * d.length), d.body))
    }

    /// Signed distance to the glass and its water: negative inside.
    fn distance(&self, x: f32, y: f32) -> f32 {
        let (hw, hh) = ((self.right - self.left) / 2.0, (self.bottom - self.top) / 2.0);
        let sag = self.sag(x) / 2.0;
        let bar = rounded_rect(x - (self.left + hw), y - (self.top + hh + sag), hw, hh + sag, hh + sag);
        let Some(Teardrop { from: a, toward: u, length: h, neck: r1, body: r2 }) = self.drop() else { return bar };
        // The drop: a capsule narrow at the edge and round at its end.
        let (qx, qy) = (x - a.0, y - a.1);
        let along = qx * u.0 + qy * u.1;
        let across = (qx * u.1 - qy * u.0).abs();
        let b = (r1 - r2) / h;
        let c = (1.0 - b * b).max(0.0).sqrt();
        let k = -b * across + c * along;
        let drop = if k < 0.0 {
            (across * across + along * along).sqrt() - r1
        } else if k > c * h {
            (across * across + (along - h).powi(2)).sqrt() - r2
        } else {
            across * c + along * b - r1
        };
        // Joined smoothly, the way water holds together.
        let join = DROP_JOIN * self.scale * self.pull.min(1.0);
        let t = (0.5 + 0.5 * (drop - bar) / join).clamp(0.0, 1.0);
        drop + (bar - drop) * t - join * t * (1.0 - t)
    }

    /// Which way the surface faces at `x`, `y`.
    fn normal(&self, x: f32, y: f32) -> (f32, f32) {
        let e = 0.5;
        let nx = self.distance(x + e, y) - self.distance(x - e, y);
        let ny = self.distance(x, y + e) - self.distance(x, y - e);
        let len = (nx * nx + ny * ny).sqrt().max(1e-6);
        (nx / len, ny / len)
    }

    /// Everything it touches, shadow and glints included.
    fn bounds(&self) -> (f32, f32, f32, f32) {
        let s = self.scale;
        let mut low = self.bottom + SWELL * s * 1.2 + RIPPLE_H * s;
        let (mut left, mut right) = (self.left, self.right);
        if let Some(((cx, cy), r)) = self.drop_body() {
            low = low.max(cy + r + 4.0 * s);
            left = left.min(cx - r - 4.0 * s);
            right = right.max(cx + r + 4.0 * s);
        }
        let pad = 4.0 * s;
        (left - pad, self.top - pad, right + pad, low + pad)
    }
}

/// The handle's edges in a window `middle` across, at `scale`: left,
/// right, top, bottom.
fn handle_rect(middle: f32, scale: f32) -> (f32, f32, f32, f32) {
    let (half, top) = (HANDLE_W * scale / 2.0, HANDLE_Y * scale);
    (middle - half, middle + half, top, top + HANDLE_H * scale)
}

/// Where along the handle the drop gathers for a pointer at `x`: under
/// it, kept off the rounded ends.
fn drop_x(middle: f32, scale: f32, x: f32) -> f32 {
    let (left, right, top, bottom) = handle_rect(middle, scale);
    let end = (bottom - top) / 2.0 + 2.0 * scale;
    x.clamp(left + end, right - end)
}

/// How strongly a pointer at `x`, `y` (in the window) is felt by a handle
/// at `middle`, at `scale`: 1 right by it, falling away fast.
fn pull_at(middle: f32, scale: f32, x: f32, y: f32) -> f32 {
    let (left, right, _, bottom) = handle_rect(middle, scale);
    // From the handle itself, not its middle.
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

/// Where everything goes, for the monitors and scale at hand.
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
}

impl Layout {
    /// For `monitors` at `scale` (1 at 100%), no wider than `room`.
    fn new(monitors: &[Monitor], scale: f32, room: f32) -> Layout {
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
        let panel_w = 2.0 * pad + cards_w.iter().sum::<f32>() + gap * (n - 1.0).max(0.0);
        let panel_h = (PAD_TOP * scale).round() + thumb_h + (LABEL_H * scale).round() + (PAD_BOTTOM * scale).round();
        let width = (panel_w + 2.0 * (MARGIN * scale).round()).max(HOT_W * scale).ceil() as i32 & !1;
        let height = (panel_h + (MARGIN * scale + SHADOW_Y * scale).round()).ceil() as i32;
        let middle = width as f32 / 2.0;
        let mut x = (middle - panel_w / 2.0).round() + pad;
        let y = (PAD_TOP * scale).round();
        let cards = cards_w
            .iter()
            .map(|&w| {
                let card = Card { x, y, w, h: thumb_h };
                x += w + gap;
                card
            })
            .collect();
        Layout { scale, width, height, middle, panel_w, panel_h, cards }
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
struct Text {
    width: i32,
    height: i32,
    coverage: Vec<u8>,
}

/// A card's labels, made for one scale.
struct Labels {
    number: Text,
    size: Text,
    main: Option<Text>,
}

struct State {
    hwnd: HWND,
    owner: HWND,
    hooks: Hooks,
    monitors: Vec<Monitor>,
    showing: usize,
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
    hover: Option<usize>,
    hovers: Vec<Tween>,
    pressed: Option<usize>,
    /// The ring around the monitor showing, by card (fractional between).
    ring: Tween,
    thumbs: Vec<Option<Thumb>>,
    labels: Option<(f32, Vec<Labels>)>,
    tracking: bool,
    animating: bool,
    accent: [f32; 3],
    animations: bool,
    surface: Option<Surface>,
    /// How strongly the pointer is felt, 0 to 1, and where it is across.
    pull: f32,
    pointer_x: f32,
    pointer_y: f32,
    handle: Handle,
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
            wanted: false,
            shown: false,
            layout: Layout::new(&[], 1.0, f32::MAX),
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
            tracking: false,
            animating: false,
            accent: accent_color(),
            animations: animations_on(),
            surface: None,
            pull: 0.0,
            pointer_x: 0.0,
            pointer_y: 0.0,
            handle: Handle::still(0.0),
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
            self.hovers = vec![Tween::still(0.0); monitors.len()];
            self.labels = None;
            self.hover = None;
            self.pressed = None;
            self.monitors = monitors;
            self.ring = Tween::still(showing as f32);
        } else if showing != self.showing {
            self.ring.retarget(showing as f32, GLIDE, Curve::Arrive, now);
        }
        self.showing = showing;
        self.wanted = wanted && self.monitors.len() >= 2;
        if !self.wanted {
            self.close_now();
        }
        self.relayout();
        // Thumbnails stop when the stream does; ask the new one.
        if self.opening && self.wanted {
            self.asking = false;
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
        let layout = Layout::new(&self.monitors, scale, (r.right - r.left) as f32);
        if layout != self.layout {
            if layout.scale != self.layout.scale {
                self.labels = None;
            }
            for t in self.thumbs.iter_mut().flatten() {
                t.fitted = None;
            }
            self.layout = layout;
            self.settle_handle();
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
        let shape = self.shape(p);
        rounded_box(x, y, shape.middle, shape.w, shape.h, shape.radius) <= 0.5
    }

    /// The panel's outline at openness `p`: from the handle to the full
    /// panel.
    fn shape(&self, p: f32) -> Shape {
        let s = self.layout.scale;
        let p = if self.animations {
            p
        } else if p > 0.0 {
            1.0
        } else {
            0.0
        };
        let lerp = |a: f32, b: f32| a + (b - a) * p;
        let (left, right, top, bottom) = handle_rect(self.layout.middle, s);
        Shape {
            middle: self.layout.middle,
            w: lerp(right - left, self.layout.panel_w),
            h: lerp(bottom, self.layout.panel_h),
            radius: lerp((bottom - top) / 2.0, PANEL_RADIUS * s),
            ear: lerp(0.0, EAR * s),
        }
    }

    /// Puts the drop away, at once.
    fn settle_handle(&mut self) {
        self.handle = Handle::still(self.layout.middle);
        self.pull = 0.0;
    }

    /// Feels where the pointer is: right by the handle, a drop gathers.
    /// Also keeps the glass behind an open panel fresh.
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

    /// Moves the water's springs on to `now`: true while they move.
    fn step_handle(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.stepped).as_secs_f32().min(0.05);
        self.stepped = now;
        let l = &self.layout;
        let s = l.scale;
        let (left, right, _, bottom) = handle_rect(l.middle, s);
        let x = drop_x(l.middle, s, self.pointer_x);
        let light = self.pointer_x.clamp(left, right);
        let h = &mut self.handle;
        // Where the drop gathers moves only while it shows.
        if h.pull.at < 0.01 && self.pull > 0.0 {
            h.drop_x = Spring::still(x);
            h.light = Spring::still(light);
        }
        // Let go: the water draws back and a ripple runs along the edge.
        if self.pull == 0.0 && h.pull.at > 0.3 && h.ripple.is_none() && self.animations {
            h.ripple = Some(Ripple { x: h.drop_x.at, start: now, height: h.pull.at.min(1.0) });
        }
        if h.ripple.is_some_and(|r| now.saturating_duration_since(r.start) >= RIPPLE_LIFE) {
            h.ripple = None;
        }
        let lean = if self.pull > 0.0 {
            let down = (self.pointer_y - bottom).max(2.0 * s);
            (self.pointer_x - h.drop_x.at).atan2(down).clamp(-LEAN_MOST, LEAN_MOST)
        } else {
            0.0
        };
        let swell = if self.pull < h.pull.at { RETRACT_SPRING } else { SWELL_SPRING };
        let mut moving = h.pull.step(self.pull, dt, swell);
        moving |= h.drop_x.step(x, dt, SLIDE_SPRING);
        moving |= h.lean.step(lean, dt, SLIDE_SPRING);
        moving |= h.light.step(light, dt, SLIDE_SPRING);
        moving || h.ripple.is_some()
    }

    /// The handle as it is drawn at `now`.
    fn liquid(&self, now: Instant) -> Liquid {
        let s = self.layout.scale;
        let (left, right, top, bottom) = handle_rect(self.layout.middle, s);
        let h = &self.handle;
        let pull = h.pull.at.clamp(0.0, 1.25);
        Liquid {
            left,
            right,
            top,
            bottom,
            x: h.drop_x.at,
            // Without Windows' animations, no water: it only brightens.
            pull: if self.animations { pull } else { 0.0 },
            lean: h.lean.at,
            light: h.light.at,
            glow: pull.min(1.0),
            ripple: h
                .ripple
                .filter(|_| self.animations)
                .map(|r| (r.x, now.saturating_duration_since(r.start).as_secs_f32(), r.height)),
            scale: s,
        }
    }

    fn card_at(&self, x: f32, y: f32) -> Option<usize> {
        if self.openness(Instant::now()) < 0.9 {
            return None;
        }
        self.layout.cards.iter().position(|c| c.contains(x, y, self.layout.scale))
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
        let hover = self.card_at(x, y);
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
        self.pressed = self.card_at(x, y);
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
        if self.card_at(x, y) == Some(i) && i != self.showing {
            (self.hooks.pick)(i);
            // The ring glides there now; the other side confirms.
            self.showing = i;
            self.ring.retarget(i as f32, GLIDE, Curve::Arrive, Instant::now());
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

    /// Paints the notch into `px` (premultiplied BGRA, the window's size):
    /// true while something still moves.
    fn paint(&mut self, px: &mut [u8], now: Instant) -> bool {
        px.fill(0);
        let l = self.layout.clone();
        let s = l.scale;
        let p = self.openness(now);
        // Without Windows' animations, it only fades.
        let fade = if self.animations { 1.0 } else { p };
        let mut moving = !self.open.done(now);
        moving |= self.step_handle(now);
        let shape = self.shape(p);
        let mut canvas = Canvas { px, width: l.width, height: l.height };

        if p < 0.05 {
            // Where the pointer opens it, all but invisible (Windows passes
            // the pointer through where nothing is drawn).
            let (hot, mid) = (HOT_W * s / 2.0, l.middle);
            canvas.fill_rect(mid - hot, 0.0, mid + hot, HOT_H * s, WHITE, 1.0 / 255.0);
        }
        if p > 0.001 {
            // The panel grows out of the handle, which melts into it.
            let body = if self.animations { (p / 0.3).min(1.0) } else { fade };
            let sa = SHADOW_ALPHA * p.min(1.0) * body;
            canvas.shadow(&shape, SHADOW_Y * s * p, SHADOW_BLUR * s, sa);
            canvas.panel(&shape, self.backdrop.as_ref(), body, 0.08 * body);
        }
        let glass = if self.animations { 1.0 - (p / 0.22).min(1.0) } else { 1.0 - fade };
        if glass > 0.0 {
            canvas.glass(&self.liquid(now), glass);
        }

        if p > 0.25 && !self.monitors.is_empty() {
            moving |= self.paint_cards(&mut canvas, &shape, p, fade, now);
        }
        moving
    }

    fn paint_cards(&mut self, canvas: &mut Canvas, shape: &Shape, p: f32, fade: f32, now: Instant) -> bool {
        let l = self.layout.clone();
        let s = l.scale;
        let mut moving = !self.ring.done(now) || self.hovers.iter().any(|t| !t.done(now));
        let animations = self.animations;
        let content = |i: usize| {
            let start = 0.3 + 0.05 * i as f32;
            let t = ((p - start) / 0.55).clamp(0.0, 1.0);
            let t = if animations { Curve::Arrive.at(t) } else { 1.0 };
            t * fade
        };
        let labels = self.labels.take();
        for (i, card) in l.cards.iter().enumerate() {
            let c = content(i);
            if c <= 0.0 {
                continue;
            }
            let dy = if self.animations { -((1.0 - c / fade.max(0.001)) * SETTLE * s).round() } else { 0.0 };
            let card = Card { y: card.y + dy, ..*card };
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
            let dy = if self.animations { -((1.0 - c / fade.max(0.001)) * SETTLE * s).round() } else { 0.0 };
            let y = ca.y + dy - gap;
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
/// joined to the edge by concave ears.
struct Shape {
    middle: f32,
    w: f32,
    h: f32,
    radius: f32,
    ear: f32,
}

impl Shape {
    /// How much of the pixel at `x`, `y` (its middle) is inside.
    fn coverage(&self, x: f32, y: f32) -> f32 {
        let body = (0.5 - rounded_box(x, y, self.middle, self.w, self.h, self.radius)).clamp(0.0, 1.0);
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
struct Canvas<'a> {
    px: &'a mut [u8],
    width: i32,
    height: i32,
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

    fn shadow(&mut self, shape: &Shape, dy: f32, blur: f32, alpha: f32) {
        let Shape { middle, w, h, radius: r, .. } = *shape;
        let (xs, ys) = self.span(middle - w / 2.0 - blur, 0.0, middle + w / 2.0 + blur, h + dy + blur);
        for y in ys {
            for x in xs.clone() {
                let d = rounded_box(x as f32 + 0.5, y as f32 + 0.5 - dy, middle, w, h, r);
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
        let (xs, ys) = self.span(shape.middle - half, 0.0, shape.middle + half, shape.h);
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
                let d = rounded_box(fx, fy, shape.middle, shape.w, shape.h, shape.radius);
                let line = (1.0 - (d + 1.0).abs()).clamp(0.0, 1.0);
                if line > 0.0 && fy > shape.ear {
                    self.blend(x, y, WHITE, edge * line * cov);
                }
            }
        }
    }

    /// The handle, at `alpha`, lit from above the way a glass rod and a
    /// bead of water are: a fine bright line along the top, a thin dark
    /// rim where the edge bends the picture away, and the light that
    /// passes through gathered inside, low, as a soft crescent (in the
    /// drop most of all). A pin of light high on the drop; the pointer's
    /// light, and a let-go's gleam, run along the top. A tight shadow so
    /// it reads on light pictures too.
    fn glass(&mut self, liquid: &Liquid, alpha: f32) {
        // Light off glass is a touch cool, light through it a touch warm.
        const COOL: [f32; 3] = [0.93, 0.97, 1.0];
        const WARM: [f32; 3] = [1.0, 0.98, 0.94];
        let s = liquid.scale;
        let (x0, y0, x1, y1) = liquid.bounds();
        let (xs, ys) = self.span(x0, y0, x1, y1);
        let body = liquid.drop_body();
        let p = liquid.pull.min(1.0);
        let glow = liquid.glow;
        for y in ys {
            for x in xs.clone() {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let under = liquid.distance(fx, fy - 0.8 * s);
                let shade = (1.0 - (under / (1.8 * s)).clamp(0.0, 1.0)).powi(2);
                self.blend(x, y, [0.0; 3], 0.11 * shade * alpha);
                let d = liquid.distance(fx, fy);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let a = cov * alpha;
                let (_, ny) = liquid.normal(fx, fy);
                let (up, down) = ((-ny).max(0.0), ny.max(0.0));
                // 1 on the edge, 0 a pixel in.
                let rim = (1.0 + d / (0.9 * s)).clamp(0.0, 1.0);
                // Clear, a breath lighter than what is behind.
                self.blend(x, y, WHITE, (0.11 + 0.05 * glow) * a);
                // The lower edge bends the picture away: a thin dark line.
                self.blend(x, y, [0.0; 3], 0.20 * down * down * rim.powi(3) * a);
                // Light through it, gathered low inside.
                let inside = (-((d + 0.9 * s) / (0.8 * s)).powi(2)).exp();
                self.blend(x, y, WARM, (0.14 + 0.08 * glow) * down.sqrt() * inside * a);
                // The sky off its top, the pointer's light and the gleam.
                let near = (-((fx - liquid.light) / (8.0 * s)).powi(2)).exp();
                let top = 0.42 + 0.30 * glow * near + 0.45 * liquid.gleam(fx);
                self.blend(x, y, COOL, top.min(0.95) * up.powi(3) * rim.powf(1.2) * a);
                // The drop: a crescent of light low in it, a pin up high.
                if let Some(((cx, cy), r)) = body {
                    let (dx, dy) = ((fx - cx) / r, (fy - cy) / r);
                    let far = (dx * dx + dy * dy).sqrt();
                    if far < 1.0 {
                        // Water: clearer and brighter than the glass.
                        self.blend(x, y, WHITE, 0.08 * p * (1.0 - far * far) * a);
                        let low = (dx * liquid.lean.sin() + dy * liquid.lean.cos()).max(0.0);
                        let crescent = (-((far - 0.6) / 0.3).powi(2)).exp() * low.sqrt();
                        self.blend(x, y, WARM, 0.42 * p * crescent * a);
                    }
                    let pin = ((dx + 0.38).powi(2) + (dy + 0.42).powi(2)).sqrt() / 0.34;
                    self.blend(x, y, WHITE, 0.9 * p * (1.0 - pin).clamp(0.0, 1.0).powf(1.5) * a);
                }
            }
        }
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
    fn stroke_box(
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
    fn text(&mut self, shape: &Shape, text: &Text, x0: f32, y0: f32, color: [f32; 3], alpha: f32, right: f32) {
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
fn ui_face() -> Vec<u16> {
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
fn render_text(text: &str, face: &[u16], px: f32, bold: bool, pad: i32) -> Text {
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
struct Surface {
    dc: HDC,
    owns_dc: bool,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl Surface {
    fn new(width: i32, height: i32) -> windows::core::Result<Self> {
        // SAFETY: a memory DC of our own.
        let dc = unsafe { CreateCompatibleDC(None) };
        let mut s = Self::with_dc(dc, width, height)?;
        s.owns_dc = true;
        Ok(s)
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

    fn pixels(&mut self) -> &mut [u8] {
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
fn animations_on() -> bool {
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
            Monitor { width: 2880, height: 1800, primary: true },
            Monitor { width: 1920, height: 1080, primary: false },
        ]
    }

    #[test]
    fn cards_take_their_monitors_shape_and_fit_the_screen() {
        let l = Layout::new(&monitors(), 1.0, 1920.0);
        assert_eq!(l.cards.len(), 2);
        assert_eq!((l.cards[0].w, l.cards[0].h), (147.0, 92.0));
        assert_eq!(l.cards[1].w, 164.0);
        assert_eq!(l.cards[1].x - (l.cards[0].x + l.cards[0].w), GAP);
        assert_eq!(l.panel_w, 147.0 + 164.0 + GAP + 2.0 * PAD_X);
        // Centred in the window.
        assert!((l.cards[0].x - (l.middle - l.panel_w / 2.0 + PAD_X)).abs() <= 1.0);
        // At 150% everything is half again as big.
        let big = Layout::new(&monitors(), 1.5, 2880.0);
        assert_eq!(big.cards[0].h, 138.0);
        assert_eq!(big.thumbnail_size(), (245, 138));
        // Eight monitors on a small screen still fit.
        let many = Layout::new(&[monitors()[1]; 8], 1.0, 1024.0);
        assert!(many.width <= 1024, "{}", many.width);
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
        let shape = Shape { middle: 100.0, w: 80.0, h: 40.0, radius: 10.0, ear: 8.0 };
        assert_eq!(shape.coverage(100.0, 20.0), 1.0);
        // Square at the top, rounded at the bottom.
        assert_eq!(shape.coverage(60.5, 0.5), 1.0);
        assert_eq!(shape.coverage(60.5, 39.5), 0.0);
        // The ears: filled near the edge, hollow under their curve.
        assert_eq!(shape.coverage(59.5, 0.5), 1.0);
        assert_eq!(shape.coverage(53.5, 6.5), 0.0);
        assert_eq!(shape.coverage(40.0, 0.5), 0.0);
    }

    fn liquid(pull: f32, lean: f32) -> Liquid {
        let (left, right, top, bottom) = handle_rect(300.0, 1.0);
        Liquid { left, right, top, bottom, x: 303.0, pull, lean, light: 303.0, glow: pull, ripple: None, scale: 1.0 }
    }

    #[test]
    fn water_gathers_only_right_by_the_handle_and_settles() {
        let (middle, scale) = (300.0, 1.0);
        let (left, right, _, bottom) = handle_rect(middle, scale);
        assert_eq!(right - left, HANDLE_W);
        // Right under it, fully; off past its reach, not at all.
        assert_eq!(pull_at(middle, scale, middle, bottom), 1.0);
        assert_eq!(pull_at(middle, scale, right + REACH_X + 1.0, bottom), 0.0);
        assert_eq!(pull_at(middle, scale, middle, bottom + REACH_Y + 1.0), 0.0);
        // Falls away fast: halfway out it is faint.
        assert!(pull_at(middle, scale, middle, bottom + REACH_Y / 2.0) < 0.3);
        // The drop stays on the handle, off its rounded ends.
        assert!(drop_x(middle, scale, middle + 500.0) < right);
        assert_eq!(drop_x(middle, scale, middle + 3.0), middle + 3.0);
        // Springs get there and stop; the swell overshoots, like jelly.
        let mut spring = Spring::still(0.0);
        let (mut steps, mut over) = (0, false);
        while spring.step(1.0, 1.0 / 120.0, SWELL_SPRING) {
            over |= spring.at > 1.02;
            steps += 1;
            assert!(steps < 400, "a spring that never settles");
        }
        assert!(over);
        assert_eq!(spring.at, 1.0);
    }

    #[test]
    fn the_drop_hangs_from_a_neck_and_leans_toward_the_pointer() {
        // At rest: just the sliver, nothing below it.
        let rest = liquid(0.0, 0.0);
        assert!(rest.drop().is_none());
        assert!(rest.distance(303.0, rest.bottom + 1.0) > 0.0);
        // Drawn: the drop's body is filled, and so is the neck up to the
        // glass; beside the neck is not.
        let drawn = liquid(1.0, 0.0);
        let ((cx, cy), r) = drawn.drop_body().unwrap();
        assert!(cy > drawn.bottom + 1.0 && r > 1.5);
        assert!(drawn.distance(cx, cy) < -1.0);
        assert!(drawn.distance(303.0, drawn.bottom + 0.8) < 0.0);
        assert!(drawn.distance(303.0 + r + 2.5, cy) > 0.0);
        // Round at the bottom, light from above, dark below.
        assert!(drawn.normal(cx, cy + r).1 > 0.9);
        // Leaning right: its body is to the right of where it hangs.
        let leaning = liquid(1.0, 0.5);
        assert!(leaning.drop_body().unwrap().0.0 > 304.0);
        // A ripple dies away.
        let mut rippling = liquid(0.0, 0.0);
        rippling.ripple = Some((303.0, RIPPLE_LIFE.as_secs_f32(), 1.0));
        assert_eq!(rippling.sag(306.0), 0.0);
    }

    /// Paints the notch at rest, with a pointer right by it, half open
    /// and open, over a made-up picture of the other computer, with labels
    /// and fake thumbnails, into raw BGRA files in `target` for a look:
    /// `cargo test -p otherdesk-platform -- --ignored notch_pictures`,
    /// then e.g. `ffmpeg -f rawvideo -pix_fmt bgra -s WxH -i f.raw f.png`.
    #[test]
    #[ignore]
    fn notch_pictures() {
        let hooks = Hooks { pick: Box::new(|_| {}), thumbnails: Box::new(|_| {}) };
        let mut s = State::new(HWND::default(), HWND::default(), hooks);
        s.monitors = monitors();
        s.thumbs = vec![None, None];
        s.hovers = vec![Tween::still(0.0), Tween::still(1.0)];
        s.hover = Some(1);
        s.wanted = true;
        s.animations = true;
        for scale in [1.0, 1.5] {
            s.layout = Layout::new(&s.monitors, scale, 3000.0);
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
            // (name, openness, pull, pointer across, lean, ripple age)
            let states = [
                ("rest", 0.0, 0.0, mid, 0.0, None),
                ("near", 0.0, 0.55, mid + 4.0 * scale, 0.0, None),
                ("drawn", 0.0, 1.0, mid + 4.0 * scale, 0.0, None),
                ("side", 0.0, 1.0, mid + 8.0 * scale, 0.5, None),
                ("ripple1", 0.0, 0.15, mid + 4.0 * scale, 0.0, Some(0.08)),
                ("ripple2", 0.0, 0.0, mid + 4.0 * scale, 0.0, Some(0.25)),
                ("half", 0.5, 0.0, mid, 0.0, None),
                ("open", 1.0, 0.0, mid, 0.0, None),
            ];
            for (name, p, pull, px, lean, ripple) in states {
                s.open = Tween::still(p);
                s.pull = pull;
                s.pointer_x = px;
                s.pointer_y = s.layout.scale * 20.0;
                let mut handle = Handle::still(drop_x(mid, scale, px));
                handle.pull = Spring::still(pull);
                handle.lean = Spring::still(lean);
                handle.light = Spring::still(px);
                handle.ripple = ripple.map(|age| Ripple {
                    x: drop_x(mid, scale, px),
                    start: Instant::now() - Duration::from_secs_f32(age),
                    height: 1.0,
                });
                s.handle = handle;
                s.stepped = Instant::now();
                let mut px = vec![0u8; (w * h * 4) as usize];
                s.paint(&mut px, Instant::now());
                let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/notch");
                std::fs::create_dir_all(&dir).unwrap();
                // The handle close up, over dark and over light.
                let (cw, ch) = ((80.0 * scale) as i32, (22.0 * scale) as i32);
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
