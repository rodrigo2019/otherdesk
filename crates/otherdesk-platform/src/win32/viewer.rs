//! The window that shows another computer's screen: borderless, covering
//! the main screen, on the virtual desktop it belongs to. Each window has a
//! thread of its own; pictures reach it through a slot and a posted
//! message, so a slow network never blocks the window and a slow window
//! only skips pictures.
//!
//! While something takes its input, the window sends it the mouse over the
//! picture and, while it is in front, the keyboard: a low-level hook takes
//! every key, so Alt+Tab, the Windows key and the like reach the other
//! computer too. Ctrl+Win+Left/Right still switch desktops here (the
//! viewer presses them itself); leaving lets go of every key on the other
//! side. A small tab at the top picks which of the other computer's
//! monitors shows; a drag held against the edge of one goes on to the
//! monitor that touches it there, as it would over there.

#![allow(unsafe_code)]

mod scale;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, E_FAIL, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, ClientToScreen, CreateFontW, DEFAULT_CHARSET,
    DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FW_NORMAL, FillRect,
    GetMonitorInfoW, GetStockObject, HBRUSH, HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow, OUT_DEFAULT_PRECIS, PAINTSTRUCT, ScreenToClient, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW, ReleaseCapture, SetCapture, ToUnicodeEx, VIRTUAL_KEY,
    VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LEFT, VK_LWIN, VK_MENU, VK_PACKET, VK_RIGHT, VK_RMENU, VK_SHIFT, VK_SPACE,
};
use windows::Win32::UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWL_EXSTYLE, GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
    GetWindowThreadProcessId, HC_ACTION, HWND_TOP, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP,
    IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, KBDLLHOOKSTRUCT,
    KillTimer, LLKHF_EXTENDED, LWA_ALPHA, LoadCursorW, MSG, MoveWindow, PM_NOREMOVE, PeekMessageW, PostMessageW,
    PostQuitMessage, PostThreadMessageW, RegisterClassW, SC_KEYMENU, SW_HIDE, SW_SHOW, SW_SHOWNA, SWP_NOACTIVATE,
    SWP_NOZORDER, SetCursor, SetCursorPos, SetForegroundWindow, SetLayeredWindowAttributes, SetTimer,
    SetWindowLongPtrW, SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx, WA_INACTIVE,
    WH_KEYBOARD_LL, WM_ACTIVATE, WM_APP, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE, WM_SYSCOMMAND,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_LAYERED, WS_POPUP, WindowFromPoint,
};
use windows::Win32::UI::WindowsAndMessaging::{GetMessageExtraInfo, WM_INPUT};
use windows::core::{GUID, HSTRING, Interface, PCWSTR, w};

use super::capture::video::{Conversion, Processor};
use super::codec::GpuFrame;
use super::game::GameMouse;
use super::keymap::{usage, usage_of};
use super::notch::{self, Notch};
use super::stats::Stats;
use crate::Result;
use crate::clipboard::os_error;
use crate::desktops::DesktopId;
use crate::input::{Held, InputEvent, InputSink, MouseButton, Shortcut};
use crate::screen::{
    Frame, Monitor, PickSink, PinSink, PointerShape, Signal, SoundSink, ThumbnailSink, VideoFrame, Viewer, crossing,
};

const WM_UPDATE: u32 = WM_APP + 1;
const WM_QUIT_VIEWER: u32 = WM_APP + 2;
const WM_POINTER_SHAPE: u32 = WM_APP + 3;
const WM_MONITORS: u32 = WM_APP + 4;
const WM_THUMBNAILS: u32 = WM_APP + 5;
/// Input started or stopped going to the other computer, or what the
/// notch's buttons offer changed (the stats kept on the screen too).
const WM_INPUT_CHANGED: u32 = WM_APP + 6;
/// How the connection is doing changed.
const WM_SIGNAL: u32 = WM_APP + 7;
const WM_START_GAME: u32 = WM_APP + 8;
const WM_END_GAME: u32 = WM_APP + 9;
/// Another virtual desktop shows now.
const WM_LEAVE_DESKTOP: u32 = WM_APP + 10;
/// The main screen changed while the window was busy: cover it now.
const WM_COVER_SCREEN: u32 = WM_APP + 11;
const TIMER_DISPLAY: usize = 3;
const DISPLAY_RETRIES: u8 = 3;
const TIMER_GAME: usize = 2;
/// The window's timer for a drag resting against an edge.
const TIMER_CROSS: usize = 1;
/// How long a drag rests against the edge of the monitor showing before
/// it goes on to the one that touches it there: long enough that
/// reaching the edge on the way to something there doesn't.
const CROSS_AFTER: Duration = Duration::from_millis(300);
/// After it went on to another monitor, how long before it can go on
/// again: that one's picture takes a moment to come.
const CROSS_AGAIN_AFTER: Duration = Duration::from_millis(700);
/// Just after going on, the pointer's place comes from Windows rather
/// than from moves made before it was put down over there.
const LANDING: Duration = Duration::from_millis(150);
const FRAME_CLASS: PCWSTR = w!("OtherdeskViewer");
const PICTURE_CLASS: PCWSTR = w!("OtherdeskViewerPicture");

struct PendingFrame {
    image: VideoFrame,
    done: Box<dyn FnOnce(bool) + Send>,
    retries: u8,
}

#[derive(Default, PartialEq, Eq)]
enum KeyframeRequest {
    #[default]
    Armed,
    // Only the presenting thread's completion may consume this request. A
    // concurrent replacement on the producer thread also calls done(false).
    Pending(std::thread::ThreadId),
    Consumed,
}

impl PendingFrame {
    /// The original callback travels with the picture through bounded retries.
    /// Never retain a decoder lease for a retry, or overwrite a fresher frame.
    fn finish(mut self, slot: &Mutex<Slot>, presented: Option<Duration>, timer: bool) {
        {
            let mut slot = lock(slot);
            slot.last_present = presented;
            if presented.is_some() {
                slot.keyframe = KeyframeRequest::Armed;
            } else if slot.frame.is_none() && slot.status.as_deref().is_none_or(str::is_empty) {
                if timer && self.retries < DISPLAY_RETRIES && matches!(self.image, VideoFrame::Cpu(_)) {
                    self.retries += 1;
                    slot.frame = Some(self);
                    return;
                }
                if slot.keyframe == KeyframeRequest::Armed {
                    slot.keyframe = KeyframeRequest::Pending(std::thread::current().id());
                }
            }
        }
        // The callback may re-enter the viewer to consume a keyframe request.
        drop(self.image);
        (self.done)(presented.is_some());
    }
}

/// What other threads hand the window.
#[derive(Default)]
struct Slot {
    frame: Option<PendingFrame>,
    last_present: Option<Duration>,
    keyframe: KeyframeRequest,
    status: Option<String>,
    input: Option<InputSink>,
    /// Requests game mode exit on the window thread while it owns the mouse.
    game: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Keys still down after leaving a game. Ignore repeats until key-up.
    muted: Held,
    /// The shortcuts the other computer can do, offered while it takes
    /// our input.
    shortcuts: Vec<Shortcut>,
    /// Keys and buttons we told the other side are down.
    held: Held,
    /// The pointer standing in for the other computer's.
    pointer: Option<PointerShape>,
    /// Caps Lock is on here (it travels too, but text is made here).
    caps: bool,
    /// A dead key (an accent) waiting for the key it goes on.
    dead: Option<Stroke>,
    /// Right Alt (AltGr) is down here and the other side wasn't told:
    /// whether something was typed with it since.
    altgr: Option<bool>,
    /// The first half of a character a program is typing in two.
    half: Option<u16>,
    /// Keys down on this keyboard (by `key_id`), whether the keyboard
    /// hook kept each from this computer, and when it last saw it (ms).
    down: HashMap<u32, (bool, u32)>,
    /// The other computer's monitors and which one shows, until the
    /// window takes them.
    monitors: Option<(Vec<Monitor>, usize)>,
    /// Where to send the monitor picked.
    pick: Option<PickSink>,
    /// Where to ask for thumbnails of the monitors.
    thumbnails: Option<ThumbnailSink>,
    /// Thumbnails come, until the window takes them.
    thumbnails_came: Vec<(usize, Frame)>,
    /// Whether the other computer's sound plays here, while it shares it.
    sound: Option<bool>,
    /// Where to tell the person's choice to play it or not.
    choose_sound: Option<SoundSink>,
    /// How the connection is doing, for the notch and the stats.
    signal: Option<Signal>,
    /// Whether the connection's stats stay on the screen.
    pinned: bool,
    /// Where to tell the person's choice to keep them there or not.
    choose_pin: Option<PinSink>,
}

impl Slot {
    fn take_keyframe_request(&mut self) -> bool {
        if self.keyframe != KeyframeRequest::Pending(std::thread::current().id()) {
            return false;
        }
        self.keyframe = KeyframeRequest::Consumed;
        true
    }

    /// What goes before `event` so Right Alt suits it. Text comes out of a
    /// layout here that may not be the one over there, where Right Alt can
    /// be a plain Alt: held down, it would turn the text into a menu
    /// shortcut. So the other side hears of Right Alt only once something
    /// other than text is pressed with it, and text lets go of it first.
    fn settle_altgr(&mut self, event: &InputEvent) -> Option<InputEvent> {
        let altgr = |pressed| InputEvent::Key { usage: usage::RIGHT_ALT, pressed };
        let change = match *event {
            InputEvent::Text(_) if self.held.has_key(usage::RIGHT_ALT) => {
                self.altgr = Some(true);
                altgr(false)
            }
            InputEvent::Text(_) => {
                self.altgr = self.altgr.map(|_| true);
                return None;
            }
            InputEvent::Key { usage: usage::RIGHT_ALT, pressed: true } => {
                self.altgr = None;
                return None;
            }
            // Shift goes with AltGr to type some characters.
            InputEvent::Key { usage: usage::LEFT_SHIFT | usage::RIGHT_SHIFT, .. } => return None,
            InputEvent::Key { pressed: true, .. }
            | InputEvent::MouseButton { pressed: true, .. }
            | InputEvent::Wheel { .. } => {
                self.altgr.take()?;
                altgr(true)
            }
            _ => return None,
        };
        self.held.track(&change);
        Some(change)
    }
}

pub(crate) struct WindowViewer {
    hwnd: isize,
    slot: Arc<Mutex<Slot>>,
}

impl WindowViewer {
    pub fn open(title: &str, desktop: Option<&DesktopId>) -> Result<Self> {
        let slot = Arc::new(Mutex::new(Slot::default()));
        let (tx, rx) = mpsc::channel();
        let (title, desktop, thread_slot) = (title.to_owned(), desktop.cloned(), slot.clone());
        std::thread::Builder::new()
            .name("otherdesk-viewer".into())
            .spawn(move || {
                // SAFETY: the window and everything drawn in it live on this
                // thread, which runs its message loop until the window closes.
                match unsafe { create(&title, desktop.as_ref(), thread_slot) } {
                    Ok(hwnd) => {
                        let _ = tx.send(Ok(hwnd.0 as isize));
                        unsafe { run_loop() };
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| os_error("opening a window", e))?;
        let hwnd = rx.recv().map_err(|e| os_error("opening a window", e))??;
        Ok(WindowViewer { hwnd, slot })
    }

    fn post(&self, msg: u32) {
        // SAFETY: posting to a window that may already be gone is harmless.
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Viewer for WindowViewer {
    fn show(&self, frame: Frame) {
        self.present(frame, Box::new(|_| {}));
    }

    fn present(&self, frame: Frame, done: Box<dyn FnOnce(bool) + Send>) {
        self.present_video(VideoFrame::Cpu(frame), done);
    }

    fn last_present(&self) -> Option<Duration> {
        self.slot().last_present
    }

    fn take_keyframe_request(&self) -> bool {
        self.slot().take_keyframe_request()
    }

    fn refresh_hz(&self) -> Option<u32> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: extended monitor info carries its full size and the window
        // handle may already be gone (fall back to the primary monitor).
        unsafe {
            let monitor = MonitorFromWindow(HWND(self.hwnd as *mut _), MONITOR_DEFAULTTOPRIMARY);
            GetMonitorInfoW(monitor, std::ptr::addr_of_mut!(info).cast()).ok().ok()?;
        }
        super::capture::current_hz(&info.szDevice)
    }

    fn present_video(&self, frame: VideoFrame, done: Box<dyn FnOnce(bool) + Send>) {
        let replaced = self.slot().frame.replace(PendingFrame { image: frame, done, retries: 0 });
        if let Some(old) = replaced {
            (old.done)(false);
        } else {
            self.post(WM_UPDATE);
        }
    }

    fn status(&self, text: &str) {
        self.slot().status = Some(text.to_owned());
        self.post(WM_UPDATE);
    }

    fn set_input(&self, sink: Option<InputSink>) {
        reset_input(&self.slot, |s| s.input = sink);
        self.post(WM_INPUT_CHANGED);
    }

    fn leave_desktop(&self) {
        self.post(WM_LEAVE_DESKTOP);
    }

    fn shortcuts(&self, offered: &[Shortcut]) {
        let before = std::mem::replace(&mut self.slot().shortcuts, offered.to_vec());
        if before != offered {
            self.post(WM_INPUT_CHANGED);
        }
    }

    fn pointer(&self, shape: Option<PointerShape>) {
        let before = std::mem::replace(&mut self.slot().pointer, shape);
        if before != shape {
            self.post(WM_POINTER_SHAPE);
        }
    }

    fn screen_size(&self) -> Option<(u32, u32)> {
        let r = main_screen();
        Some(((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32))
    }

    fn monitors(&self, list: &[Monitor], showing: usize) {
        self.slot().monitors = Some((list.to_vec(), showing));
        self.post(WM_MONITORS);
    }

    fn set_pick(&self, pick: Option<PickSink>) {
        self.slot().pick = pick;
    }

    fn set_thumbnails(&self, ask: Option<ThumbnailSink>) {
        self.slot().thumbnails = ask;
    }

    fn sound(&self, playing: Option<bool>) {
        let before = std::mem::replace(&mut self.slot().sound, playing);
        if before != playing {
            self.post(WM_INPUT_CHANGED);
        }
    }

    fn set_sound(&self, choose: Option<SoundSink>) {
        self.slot().choose_sound = choose;
    }

    fn signal(&self, signal: Option<Signal>) {
        let mut slot = self.slot();
        if slot.signal != signal {
            slot.signal = signal;
            drop(slot);
            self.post(WM_SIGNAL);
        }
    }

    fn pin_signal(&self, pinned: bool) {
        let before = std::mem::replace(&mut self.slot().pinned, pinned);
        if before != pinned {
            self.post(WM_INPUT_CHANGED);
        }
    }

    fn set_pin_signal(&self, choose: Option<PinSink>) {
        self.slot().choose_pin = choose;
    }

    fn thumbnail(&self, monitor: usize, frame: Frame) {
        let mut slot = self.slot();
        slot.thumbnails_came.retain(|(m, _)| *m != monitor);
        slot.thumbnails_came.push((monitor, frame));
        let first = slot.thumbnails_came.len() == 1;
        drop(slot);
        if first {
            self.post(WM_THUMBNAILS);
        }
    }
}

impl Drop for WindowViewer {
    fn drop(&mut self) {
        self.post(WM_QUIT_VIEWER);
    }
}

/// Local rendering errors must not act like a remote status: the next
/// successful picture clears them, even if the host never sends a status.
#[derive(Default)]
struct DisplayStatus {
    remote: String,
    failed: bool,
    cooling_down: bool,
}

impl DisplayStatus {
    fn text(&self) -> &str {
        if self.remote.is_empty() && self.failed {
            "This computer can't display the picture right now."
        } else {
            &self.remote
        }
    }

    fn take_update(&mut self, slot: &mut Slot) -> (Option<PendingFrame>, bool) {
        let status = slot.status.take();
        let changed = status.is_some();
        if let Some(text) = status {
            self.remote = text;
        }
        // During backoff, producers still replace the pending picture. A
        // remote status takes precedence and discards it immediately.
        let frame = if self.cooling_down && self.remote.is_empty() { None } else { slot.frame.take() };
        (frame, changed)
    }

    /// Whether the visible error state changed. A timer alone doesn't clear it.
    fn complete(&mut self, submitted: bool) -> bool {
        let was_failed = self.failed;
        self.failed = !submitted;
        self.cooling_down = self.failed;
        was_failed != self.failed
    }
}

/// The window's state, kept by its thread.
struct Window {
    hwnd: HWND,
    picture: HWND,
    slot: Arc<Mutex<Slot>>,
    status: DisplayStatus,
    /// The size of the picture showing, for fitting it in the window.
    size: Option<(u32, u32)>,
    gpu: Option<Gpu>,
    /// Where we last told the other side the pointer is.
    pointer: Option<(u16, u16)>,
    /// Takes the keyboard while the window is in front.
    keys: Option<KeyThread>,
    game: Option<GameMouse>,
    /// The tab at the top that picks which monitor shows.
    notch: Notch,
    /// The connection's stats, in a corner, when asked for.
    stats: Stats,
    /// The other computer's monitors, and which one shows.
    monitors: Vec<Monitor>,
    showing: usize,
    /// A drag resting against an edge: the monitor it goes on to once it
    /// rested there long enough.
    crossing: Option<usize>,
    /// When a drag last went on to another monitor.
    crossed: Option<Instant>,
}

struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap: Option<(IDXGISwapChain1, u32, u32)>,
    scaler: Option<scale::Scaler>,
    software_scale: bool,
    video: Option<Processor>,
    failed_video: Option<((u32, u32), (u32, u32))>,
    shared: Option<ID3D11Multithread>,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
}

/// Makes the window and what goes in it, all hidden, and its state.
unsafe fn build(title: &str, hidden_first: bool, slot: Arc<Mutex<Slot>>) -> Result<HWND> {
    let fail = |e: windows::core::Error| os_error("opening a window", e);
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let instance = GetModuleHandleW(None).map_err(fail)?;
        register(instance, FRAME_CLASS, HBRUSH(GetStockObject(BLACK_BRUSH).0))?;
        register(instance, PICTURE_CLASS, HBRUSH::default())?;
        let r = main_screen();
        let hwnd = CreateWindowExW(
            if hidden_first { WS_EX_LAYERED } else { Default::default() },
            FRAME_CLASS,
            &HSTRING::from(title),
            WS_POPUP | WS_CLIPCHILDREN,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(fail)?;
        let picture = CreateWindowExW(
            Default::default(),
            PICTURE_CLASS,
            None,
            WS_CHILD,
            0,
            0,
            1,
            1,
            Some(hwnd),
            None,
            Some(instance.into()),
            None,
        )
        .map_err(fail)?;
        let (pick_slot, ask_slot, key_slot, sound_slot) = (slot.clone(), slot.clone(), slot.clone(), slot.clone());
        let pin_slot = slot.clone();
        let owner = hwnd.0 as isize;
        // Made first, so the notch opens over it.
        let stats = Stats::create(hwnd, instance)?;
        let notch = Notch::create(
            hwnd,
            instance,
            notch::Hooks {
                pick: Box::new(move |i| {
                    if let Some(pick) = lock(&pick_slot).pick.clone() {
                        pick(i);
                    }
                }),
                thumbnails: Box::new(move |size| {
                    if let Some(ask) = lock(&ask_slot).thumbnails.clone() {
                        ask(size);
                    }
                }),
                shortcut: Box::new(move |shortcut| {
                    trace(format!("shortcut {shortcut:?} from the notch"));
                    send_input(&key_slot, InputEvent::Shortcut(shortcut));
                }),
                sound: Box::new(move |on| {
                    let choose = {
                        let mut slot = lock(&sound_slot);
                        slot.sound = Some(on);
                        slot.choose_sound.clone()
                    };
                    if let Some(choose) = choose {
                        choose(on);
                    }
                }),
                game: Box::new(move || {
                    let _ = PostMessageW(Some(HWND(owner as *mut _)), WM_START_GAME, WPARAM(0), LPARAM(0));
                }),
                pin: Box::new(move |on| {
                    let choose = {
                        let mut slot = lock(&pin_slot);
                        slot.pinned = on;
                        slot.choose_pin.clone()
                    };
                    if let Some(choose) = choose {
                        choose(on);
                    }
                    // The stats follow, from the window's own messages
                    // (posting to it is harmless once it is gone).
                    let _ = PostMessageW(Some(HWND(owner as *mut _)), WM_INPUT_CHANGED, WPARAM(0), LPARAM(0));
                }),
            },
        )?;
        WINDOW.with(|w| {
            *w.borrow_mut() = Some(Window {
                hwnd,
                picture,
                slot,
                status: DisplayStatus::default(),
                size: None,
                gpu: None,
                pointer: None,
                keys: None,
                game: None,
                notch,
                stats,
                monitors: Vec::new(),
                showing: 0,
                crossing: None,
                crossed: None,
            })
        });
        Ok(hwnd)
    }
}

unsafe fn create(title: &str, desktop: Option<&DesktopId>, slot: Arc<Mutex<Slot>>) -> Result<HWND> {
    unsafe {
        let hwnd = build(title, desktop.is_some(), slot)?;
        // The keyboard hook stays as long as the window: Windows doesn't
        // always say the window came to the front (switching desktops),
        // and a key it doesn't take is a key both computers act on.
        WINDOW.with(|w| {
            if let Some(w) = w.borrow_mut().as_mut() {
                w.keys = KeyThread::start(hwnd, w.slot.clone());
            }
        });
        if let Some(desktop) = desktop {
            // Windows moves only windows that are showing: show it fully
            // transparent, move it, then make it opaque over there.
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            let moved = move_to_desktop(hwnd, desktop);
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED.0 as isize));
            if let Err(e) = moved {
                let _ = DestroyWindow(hwnd);
                return Err(os_error("putting the window on its desktop", e));
            }
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(hwnd)
    }
}

unsafe fn register(instance: HMODULE, class: PCWSTR, background: HBRUSH) -> Result<()> {
    unsafe {
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: background,
            lpszClassName: class,
            ..Default::default()
        };
        // Fails harmlessly when another window registered it already.
        RegisterClassW(&wc);
    }
    Ok(())
}

unsafe fn move_to_desktop(hwnd: HWND, desktop: &DesktopId) -> windows::core::Result<()> {
    let guid = GUID::try_from(desktop.0.trim_matches(|c| c == '{' || c == '}'))?;
    unsafe {
        let manager: IVirtualDesktopManager = CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL)?;
        // The window may take a moment to count as shown.
        let mut last = Ok(());
        for _ in 0..20 {
            last = manager.MoveWindowToDesktop(hwnd, &guid);
            if last.is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        last
    }
}

unsafe fn run_loop() {
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // Keys aren't made into characters here: `typed` does that, and
            // keeps the accent typed before. Windows would keep one too, and
            // the two together type "''" for an accent and lose it on the
            // next letter. No window of this thread takes text anyway.
            // Text a program types is no key, and comes out as WM_CHAR.
            let key = matches!(msg.message, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP);
            let text = is_packet(msg.wParam) && GetMessageExtraInfo().0 as usize != super::input::MARK;
            if !key || text {
                let _ = TranslateMessage(&msg);
            }
            DispatchMessageW(&msg);
        }
    }
    if let Some(window) = WINDOW.with(|w| w.borrow_mut().take()) {
        let pending = lock(&window.slot).frame.take();
        if let Some(frame) = pending {
            (frame.done)(false);
        }
    }
}

fn trace(line: String) {
    super::virtual_files::trace_line(format!("viewer: {line}"));
}

/// Switches to the desktop left or right of this one, as Ctrl+Win+arrow
/// does: the viewer kept those keys from Windows, so it presses them here
/// itself (marked as ours, so its own hook lets them through).
fn switch_desktop(left: bool) {
    let key = |vk: VIRTUAL_KEY, up: bool| {
        let mut flags = if up { KEYEVENTF_KEYUP } else { Default::default() };
        if vk == VK_LWIN || vk == VK_LEFT || vk == VK_RIGHT {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: vk, dwFlags: flags, dwExtraInfo: super::input::MARK, ..Default::default() },
            },
        }
    };
    let arrow = if left { VK_LEFT } else { VK_RIGHT };
    let keys = [VK_LCONTROL, VK_LWIN, arrow];
    let inputs: Vec<INPUT> =
        keys.iter().map(|&k| key(k, false)).chain(keys.iter().rev().map(|&k| key(k, true))).collect();
    trace(format!("switching desktops {}", if left { "left" } else { "right" }));
    let _ = super::input::send(&inputs);
}

/// The main monitor, in real pixels whichever thread asks: one that isn't
/// DPI-aware would get it scaled down (1707×960 for a 2560×1440 screen at
/// 150%), and the other computer would send pictures that small.
fn main_screen() -> RECT {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `info` has its size filled in; the thread's DPI awareness is
    // put back as it was.
    unsafe {
        let was = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        let _ = GetMonitorInfoW(monitor, &mut info);
        if !was.is_invalid() {
            SetThreadDpiAwarenessContext(was);
        }
    }
    info.rcMonitor
}

/// Puts the window over the whole main screen, and what it shows where it
/// goes there. Windows tells the window its new size meanwhile, so its
/// state must not be borrowed.
fn cover_screen(hwnd: HWND) {
    let r = main_screen();
    // SAFETY: resizing our own window.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    // Nothing is said when only its place or its scale changed.
    WINDOW.with(|w| {
        if let Ok(w) = w.try_borrow()
            && let Some(w) = w.as_ref()
        {
            w.place();
        }
    });
}

/// Whether a key message is a character a program types rather than a key.
fn is_packet(wparam: WPARAM) -> bool {
    wparam.0 & 0xFFFF == usize::from(VK_PACKET.0)
}

extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let mut cover = false;
    let handled = WINDOW.with(|w| {
        let Ok(mut w) = w.try_borrow_mut() else {
            if matches!(msg, WM_DISPLAYCHANGE | WM_DPICHANGED) {
                // SAFETY: a message to our own window, for once it is done.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_COVER_SCREEN, WPARAM(0), LPARAM(0));
                }
            }
            return None;
        };
        let w = w.as_mut()?;
        if hwnd == w.picture {
            match msg {
                WM_MOUSEMOVE => {
                    w.pointer_to(lparam);
                    return Some(LRESULT(0));
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP
                | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                    w.button(msg, wparam, lparam);
                    return Some(LRESULT(if matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP) { 1 } else { 0 }));
                }
                WM_SETCURSOR if w.sink().is_some() => {
                    w.set_pointer();
                    return Some(LRESULT(1));
                }
                _ => {}
            }
            // The swap chain draws all of the picture window.
            return (msg == WM_ERASEBKGND || msg == WM_PAINT).then(|| {
                if msg == WM_PAINT {
                    // SAFETY: validating the paint request.
                    unsafe {
                        let mut ps = PAINTSTRUCT::default();
                        BeginPaint(hwnd, &mut ps);
                        let _ = EndPaint(hwnd, &ps);
                    }
                }
                LRESULT(1)
            });
        }
        if hwnd != w.hwnd {
            return None;
        }
        match msg {
            WM_MONITORS => {
                let (given, wanted) = {
                    let s = lock(&w.slot);
                    (s.monitors.clone(), s.pick.is_some())
                };
                lock(&w.slot).monitors = None;
                if let Some((list, showing)) = given {
                    w.monitors.clone_from(&list);
                    w.showing = showing;
                    w.notch.set_monitors(list, showing, wanted);
                }
                Some(LRESULT(0))
            }
            WM_START_GAME => {
                w.start_game();
                Some(LRESULT(0))
            }
            WM_END_GAME => {
                w.end_game();
                Some(LRESULT(0))
            }
            WM_LEAVE_DESKTOP => {
                w.stop_crossing();
                w.release();
                Some(LRESULT(0))
            }
            WM_TIMER if wparam.0 == TIMER_GAME => {
                if w.game.as_ref().is_some_and(|mouse| !mouse.active() || lock(&w.slot).game.is_none()) {
                    w.end_game();
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wparam.0 == TIMER_DISPLAY => {
                // SAFETY: a one-shot timer owned by this window.
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_DISPLAY);
                }
                w.status.cooling_down = false;
                w.update();
                Some(LRESULT(0))
            }
            WM_INPUT => {
                if wparam.0 == 0
                    && let Some(event) = w.game.as_ref().and_then(|mouse| mouse.motion(lparam))
                {
                    w.send(event);
                }
                // DefWindowProc must clean up foreground raw input.
                None
            }
            WM_TIMER if wparam.0 == TIMER_CROSS => {
                w.cross();
                Some(LRESULT(0))
            }
            WM_INPUT_CHANGED => {
                if lock(&w.slot).game.is_none() {
                    w.end_game();
                }
                w.notch.set_game(w.sink().map(|_| w.game.is_some()));
                let (keys, sound) = {
                    let slot = lock(&w.slot);
                    (if slot.input.is_some() { slot.shortcuts.clone() } else { Vec::new() }, slot.sound)
                };
                w.notch.set_keys(keys);
                w.notch.set_sound(sound);
                w.show_signal();
                Some(LRESULT(0))
            }
            WM_SIGNAL => {
                w.show_signal();
                Some(LRESULT(0))
            }
            WM_THUMBNAILS => {
                let came = std::mem::take(&mut lock(&w.slot).thumbnails_came);
                for (monitor, frame) in came {
                    w.notch.thumbnail(monitor, frame);
                }
                Some(LRESULT(0))
            }
            WM_UPDATE => {
                w.update();
                Some(LRESULT(0))
            }
            WM_POINTER_SHAPE => {
                // Windows sets the pointer when it moves; change it now if
                // it is over the picture and still.
                let mut at = POINT::default();
                // SAFETY: plain queries.
                let over = unsafe { GetCursorPos(&mut at).is_ok() && WindowFromPoint(at) == w.picture };
                if over && w.sink().is_some() {
                    w.set_pointer();
                }
                Some(LRESULT(0))
            }
            WM_PAINT => {
                w.paint();
                Some(LRESULT(0))
            }
            WM_SIZE => {
                w.place();
                None
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let delta = i32::from((wparam.0 >> 16) as u16 as i16);
                let (dx, dy) = if msg == WM_MOUSEWHEEL { (0, delta) } else { (delta, 0) };
                w.send(InputEvent::Wheel { dx, dy });
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                trace(format!("activate {}", wparam.0 & 0xFFFF));
                w.activated((wparam.0 & 0xFFFF) as u32 != WA_INACTIVE);
                None
            }
            // Keys the hook let through: ours, or ones it left for this
            // computer, which go on as usual.
            // SAFETY: plain query about the message being handled.
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP
                if unsafe { GetMessageExtraInfo() }.0 as usize == super::input::MARK =>
            {
                None
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let scan = ((lparam.0 >> 16) & 0xFF) as u32;
                let extended = (lparam.0 >> 24) & 1 == 1;
                let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                if is_packet(wparam) {
                    // Its text comes as WM_CHAR.
                    if pressed && w.sink().is_some() {
                        w.hook_again("a program's text");
                    }
                    return Some(LRESULT(0));
                }
                w.key_message(scan, extended, pressed)
            }
            WM_CHAR => {
                packet(&w.slot, wparam.0 as u16, true);
                Some(LRESULT(0))
            }
            // Alt goes to the other computer; don't open a window menu here.
            WM_SYSCOMMAND if (wparam.0 & 0xFFF0) as u32 == SC_KEYMENU => Some(LRESULT(0)),
            WM_DISPLAYCHANGE | WM_DPICHANGED | WM_COVER_SCREEN => {
                w.end_game();
                cover = true;
                Some(LRESULT(0))
            }
            // It stays as long as the desktop is tied to the computer;
            // Otherdesk closes it.
            WM_CLOSE => Some(LRESULT(0)),
            WM_QUIT_VIEWER => {
                // WM_DESTROY re-enters this procedure while WINDOW is
                // borrowed. Release input and stop the loop here too.
                w.activated(false);
                w.keys = None;
                // SAFETY: our own window and message loop.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                    PostQuitMessage(0);
                }
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                w.activated(false);
                w.keys = None;
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
                Some(LRESULT(0))
            }
            _ => None,
        }
    });
    if cover {
        cover_screen(hwnd);
    }
    // SAFETY: default handling for everything else.
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

fn lock(slot: &Mutex<Slot>) -> std::sync::MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sends `event` to the other computer, if something takes our input.
fn send_input(slot: &Mutex<Slot>, event: InputEvent) {
    let (sink, first) = {
        let mut s = lock(slot);
        let Some(sink) = s.input.clone() else {
            s.held = Held::default();
            s.altgr = None;
            return;
        };
        // A disconnect can replace the sink before the window releases
        // its mouse. Never send queued motion to the next connection.
        if matches!(event, InputEvent::MouseMove { .. }) && s.game.is_none() {
            return;
        }
        let first = s.settle_altgr(&event);
        if !s.held.track(&event) {
            return;
        }
        (sink, first)
    };
    if let Some(first) = first {
        sink(first);
    }
    sink(event);
}

/// Lets go of every key and button on the other side.
fn release_input(slot: &Mutex<Slot>) {
    reset_input(slot, |_| {});
}

/// Change modes or streams atomically with draining the old holds.
/// Deliver releases to the original sink, outside the slot lock.
fn reset_input(slot: &Mutex<Slot>, change: impl FnOnce(&mut Slot)) {
    let (sink, events) = {
        let mut s = lock(slot);
        let old = s.input.clone();
        s.dead = None;
        s.altgr = None;
        s.half = None;
        let releases = s.held.release_all();
        if s.game.take().is_some() {
            for event in &releases {
                if let InputEvent::Key { usage, .. } = *event {
                    s.muted.track(&InputEvent::Key { usage, pressed: true });
                }
            }
        }
        change(&mut s);
        (old, releases)
    };
    if let Some(sink) = sink {
        for event in events {
            sink(event);
        }
    }
}

/// The keyboard hook, on a thread of its own: Windows calls a hook on the
/// thread that set it, between that thread's messages, so on the window's
/// thread every key typed on this computer would wait for the picture to
/// be drawn (and Windows quietly drops hooks that keep it waiting).
struct KeyThread {
    id: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// A viewer window, the thread that runs it, and what it shares with it.
type Hooked = (HWND, u32, Arc<Mutex<Slot>>);

thread_local! {
    /// The viewer the hook thread's hook is for.
    static KEYS: RefCell<Option<Hooked>> = const { RefCell::new(None) };
    /// Whether the viewer was in front at the last key, for the trace.
    static FRONT: Cell<Option<bool>> = const { Cell::new(None) };
}

impl KeyThread {
    fn start(hwnd: HWND, slot: Arc<Mutex<Slot>>) -> Option<Self> {
        // SAFETY: reads this (the window's) thread's keyboard state.
        lock(&slot).caps = unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) } & 1 == 1;
        let (tx, rx) = mpsc::channel();
        let raw = hwnd.0 as isize;
        // SAFETY: plain query; this is the window's thread.
        let window_thread = unsafe { GetCurrentThreadId() };
        let thread = std::thread::Builder::new()
            .name("otherdesk-keys".into())
            .spawn(move || {
                KEYS.with(|k| *k.borrow_mut() = Some((HWND(raw as *mut _), window_thread, slot)));
                // SAFETY: a hook set and taken off by this thread, which
                // runs a message loop in between.
                unsafe {
                    let mut msg = MSG::default();
                    // Makes the message queue, so the quit message can come.
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let instance = GetModuleHandleW(None).ok();
                    let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), instance.map(Into::into), 0)
                    {
                        Ok(hook) => hook,
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    };
                    let _ = tx.send(Ok(GetCurrentThreadId()));
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
                    let _ = UnhookWindowsHookEx(hook);
                }
            })
            .ok()?;
        match rx.recv() {
            Ok(Ok(id)) => {
                trace("keyboard hook set".into());
                Some(KeyThread { id, thread: Some(thread) })
            }
            Ok(Err(e)) => {
                trace(format!("can't set the keyboard hook: {e}"));
                let _ = thread.join();
                None
            }
            Err(_) => None,
        }
    }
}

impl Drop for KeyThread {
    fn drop(&mut self) {
        // SAFETY: ends the hook thread's message loop.
        unsafe {
            let _ = PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        trace("keyboard hook taken off".into());
    }
}

/// Sees every key typed on this computer while the viewer is open.
extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, `lparam` points to the key's details.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let pressed = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        // Not keys we made ourselves; but other made-up keys count, since
        // keyboard software (remappers, Logitech's, KVM programs) sends
        // the keys people press that way.
        let keep = k.dwExtraInfo != super::input::MARK
            && KEYS.with(|keys| {
                keys.borrow().as_ref().is_some_and(|(hwnd, thread, slot)| hooked(*hwnd, *thread, slot, k, pressed))
            });
        if keep {
            return LRESULT(1);
        }
    }
    // SAFETY: passing the key on as hooks must.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// The name `down` keeps a key by.
fn key_id(scan: u32, extended: bool) -> u32 {
    scan | if extended { 0x1_0000 } else { 0 }
}

/// Decides a key the hook sees: true to keep it from this computer. A
/// key pressed with the viewer in front goes to the other computer, and
/// its repeats and its release go wherever its press went, even if the
/// front changed in between: Windows starts things (the Start menu) when
/// the Windows key is let go, and a release kept from a press it saw would
/// leave the key held down here.
fn hooked(hwnd: HWND, thread: u32, slot: &Mutex<Slot>, k: &KBDLLHOOKSTRUCT, pressed: bool) -> bool {
    // SAFETY: plain queries.
    let front = unsafe {
        let front = GetForegroundWindow();
        // Any window of the viewer's: the notch is one too.
        !front.is_invalid() && GetWindowThreadProcessId(front, None) == thread
    };
    if FRONT.replace(Some(front)) != Some(front) {
        trace(if front {
            "viewer in front: keys go to the other computer".into()
        } else {
            // SAFETY: plain query.
            format!("{:?} in front, not the viewer {hwnd:?}: keys stay here", unsafe { GetForegroundWindow() })
        });
    }
    let left = || {
        let s = lock(slot);
        !s.held.is_empty() || s.altgr.is_some()
    };
    if !front && left() {
        // Gone from the front without Windows saying so.
        release_input(slot);
    }
    let (scan, extended) = (k.scanCode, k.flags.0 & LLKHF_EXTENDED.0 != 0);
    // Text a program types (a text expander, a password manager, the emoji
    // panel) comes as made-up keys whose scancode is the character.
    let text = k.vkCode == u32::from(VK_PACKET.0);
    let id = if text { 0x2_0000 | scan } else { key_id(scan, extended) };
    let act = |pressed| {
        if text { packet(slot, scan as u16, pressed) } else { key(slot, scan, extended, pressed, "hook") }
    };
    let earlier = lock(slot).down.get(&id).copied();
    if pressed {
        let keep = match earlier {
            // Held down: it repeats. One not seen for a while was let go
            // where the hook can't see (Ctrl+Alt+Del, Win+L).
            Some((keep, at)) if k.time.wrapping_sub(at) < 1000 => {
                if keep && front {
                    act(true);
                }
                keep
            }
            _ => front && act(true),
        };
        lock(slot).down.insert(id, (keep, k.time));
        keep
    } else {
        lock(slot).down.remove(&id);
        match earlier {
            Some((true, _)) => {
                act(false);
                true
            }
            Some((false, _)) => false,
            None => front && act(false),
        }
    }
}

/// Sends on `unit` of the text a program types while the viewer is in
/// front, as it is: true to keep it from this computer. Characters beyond
/// the first 65,536 (emoji) come in two halves, and go once whole.
fn packet(slot: &Mutex<Slot>, unit: u16, pressed: bool) -> bool {
    let text = {
        let mut s = lock(slot);
        if s.input.is_none() {
            return false;
        }
        if !pressed {
            return true;
        }
        join(&mut s.half, unit)
    };
    if let Some(text) = text {
        send_input(slot, InputEvent::Text(text));
    }
    true
}

/// The character `unit` completes, if it does, with the `half` before it.
fn join(half: &mut Option<u16>, unit: u16) -> Option<String> {
    let first = half.take();
    match unit {
        0xD800..=0xDBFF => {
            *half = Some(unit);
            None
        }
        // Without its first half it is no character.
        0xDC00..=0xDFFF => String::from_utf16(&[first?, unit]).ok(),
        _ => String::from_utf16(&[unit]).ok(),
    }
}

/// Keeps Windows from opening the Start menu when the Windows key, which
/// it saw pressed, is let go: it does only if no key came in between.
fn mask_windows_key() {
    let key = |up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                // A key no keyboard has.
                wVk: VIRTUAL_KEY(0xE8),
                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                dwExtraInfo: super::input::MARK,
                ..Default::default()
            },
        },
    };
    let _ = super::input::send(&[key(false), key(true)]);
}

/// Decides what to do with a key pressed while the viewer is in front:
/// true to keep it from this computer. `via` says which way it came, for
/// the trace.
fn key(slot: &Mutex<Slot>, scan: u32, extended: bool, pressed: bool, via: &str) -> bool {
    // SAFETY: plain queries.
    let layout = unsafe { GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), None)) };
    key_on(&WindowsLayout(layout), slot, scan, extended, pressed, via)
}

/// [`key`], on a keyboard with `layout`.
fn key_on(layout: &dyn Layout, slot: &Mutex<Slot>, scan: u32, extended: bool, pressed: bool, via: &str) -> bool {
    let usage = (scan <= 0xFF).then(|| usage_of(scan as u16 | if extended { 0xE000 } else { 0 })).flatten();
    let (sending, held, game) = {
        let mut s = lock(slot);
        if let Some(usage) = usage {
            let event = InputEvent::Key { usage, pressed };
            // A release may arrive during a disconnect, before the new
            // stream is ready. Don't swallow the next fresh press.
            if s.muted.has_key(usage) {
                s.muted.track(&event);
                return true;
            }
            if usage == usage::F8
                && let Some(exit) = s.game.clone()
            {
                if pressed {
                    s.muted.track(&event);
                    drop(s);
                    exit();
                }
                return true;
            }
            if s.game.is_some() && pressed && s.held.has_key(usage) {
                return true;
            }
        }
        let mut held = s.held.clone();
        if s.altgr.is_some() {
            held.track(&InputEvent::Key { usage: usage::RIGHT_ALT, pressed: true });
        }
        (s.input.is_some(), held, s.game.is_some())
    };
    trace(format!(
        "key {scan:#x}{} {} via {via} (sending: {sending})",
        if extended { " extended" } else { "" },
        if pressed { "down" } else { "up" },
    ));
    if !sending {
        if !held.is_empty() {
            release_input(slot);
        }
        return false;
    }
    // Above 0xFF: keys Windows makes up, like the Ctrl that comes with
    // AltGr; the other computer makes its own, and here they'd only get
    // in the way.
    if scan > 0xFF {
        return true;
    }
    let has = |u| held.has_key(u);
    let ctrl = has(usage::LEFT_CTRL) || has(usage::RIGHT_CTRL);
    let win = has(usage::LEFT_WIN) || has(usage::RIGHT_WIN);
    // Switching desktops stays here in either mode. Ctrl and Win
    // went to the other computer, so press the whole shortcut here.
    if ctrl && win && matches!(usage, Some(usage::LEFT | usage::RIGHT)) {
        if pressed {
            switch_desktop(usage == Some(usage::LEFT));
        }
        return true;
    }
    // Typing (no shortcut held): the text this computer's layout makes,
    // so the other computer types what is on this keyboard. Let go of
    // the key, it sends nothing, as it was never pressed over there.
    if !game && pressed && !ctrl && !win && !has(usage::LEFT_ALT) {
        match typed(slot, &held, scan, extended, layout) {
            Typed::Text(text) => {
                send_input(slot, InputEvent::Text(text));
                return true;
            }
            Typed::Before(accent) => send_input(slot, InputEvent::Text(accent)),
            Typed::Dead => return true,
            Typed::Nothing => {}
        }
    } else if !game && pressed && !usage.is_some_and(usage::is_modifier) {
        // An accent doesn't wait for what is typed after a shortcut.
        lock(slot).dead = None;
    }
    // Keys with no USB name (some laptops' own keys) do nothing anywhere.
    let Some(usage) = usage else { return true };
    if usage == usage::CAPS_LOCK && pressed && !has(usage) {
        let mut s = lock(slot);
        s.caps = !s.caps;
    }
    if usage == usage::RIGHT_ALT {
        // Kept back until it is known what it is for: `settle_altgr`.
        let mut s = lock(slot);
        if pressed && !game && !s.held.has_key(usage) {
            s.altgr.get_or_insert(false);
            return true;
        }
        if !pressed && let Some(typed) = s.altgr.take() {
            if typed {
                return true;
            }
            // Pressed alone: so it is over there.
            drop(s);
            send_input(slot, InputEvent::Key { usage, pressed: true });
        }
    }
    // Every key goes only to the other computer, Ctrl, Alt, Shift and Win
    // too: no shortcut works here while the window is in front. (Windows
    // keeps Ctrl+Alt+Del, Ctrl+Shift+Esc and Win+L to itself, whatever a
    // program does: pressed on a keyboard, their last key never reaches
    // the hook.)
    send_input(slot, InputEvent::Key { usage, pressed });
    true
}

#[derive(Debug, PartialEq)]
enum Typed {
    Text(String),
    /// An accent that goes on nothing, before a key that goes as a key
    /// (Enter, Backspace), as Windows types it.
    Before(String),
    /// An accent, waiting for the next key.
    Dead,
    Nothing,
}

/// A key pressed, with what else was down.
struct Stroke {
    vk: u32,
    scan: u32,
    state: [u8; 256],
}

/// What a keyboard layout makes of keys: Windows' own, or a stand-in for
/// tests.
trait Layout {
    /// The virtual key at `scan`, 0 for none.
    fn vk(&self, scan: u32) -> u32;
    /// What `key` types: how many UTF-16 units and the text, or less than
    /// zero for an accent (dead key). Windows remembers an accent for the
    /// next key if told to `remember`, and that key takes it.
    fn translate(&self, key: &Stroke, remember: bool) -> (i32, String);
}

struct WindowsLayout(HKL);

impl Layout for WindowsLayout {
    fn vk(&self, scan: u32) -> u32 {
        // SAFETY: a plain query.
        unsafe { MapVirtualKeyExW(scan, MAPVK_VSC_TO_VK_EX, Some(self.0)) }
    }

    fn translate(&self, key: &Stroke, remember: bool) -> (i32, String) {
        let mut buf = [0u16; 8];
        // Flag 4: leaves Windows' own dead-key memory alone.
        let flags = if remember { 0 } else { 4 };
        // SAFETY: translates into a buffer of ours.
        let n = unsafe { ToUnicodeEx(key.vk, key.scan, &key.state, &mut buf, flags, Some(self.0)) };
        let len = if n < 0 { 1 } else { n.min(8) as usize };
        (n, String::from_utf16_lossy(&buf[..len]))
    }
}

/// What the key at `scan` types with this computer's keyboard layout, the
/// keys in `held` down: the way Windows itself turns keys into text, dead
/// keys (accents) included.
fn typed(slot: &Mutex<Slot>, held: &Held, scan: u32, extended: bool, layout: &dyn Layout) -> Typed {
    // The number pad types the same everywhere, and depends on Num Lock.
    if !extended && (0x47..=0x53).contains(&scan) {
        let dead = lock(slot).dead.take();
        return dead.map_or(Typed::Nothing, |dead| Typed::Before(layout.translate(&dead, false).1));
    }
    let mut state = [0u8; 256];
    let down = |state: &mut [u8; 256], vk: VIRTUAL_KEY| state[usize::from(vk.0)] = 0x80;
    if held.has_key(usage::LEFT_SHIFT) || held.has_key(usage::RIGHT_SHIFT) {
        down(&mut state, VK_SHIFT);
    }
    // AltGr is Ctrl and Alt together, to Windows.
    if held.has_key(usage::RIGHT_ALT) {
        for vk in [VK_CONTROL, VK_MENU, VK_RMENU] {
            down(&mut state, vk);
        }
    }
    if lock(slot).caps {
        state[usize::from(VK_CAPITAL.0)] = 0x01;
    }
    let scan = scan | if extended { 0xE000 } else { 0 };
    let vk = layout.vk(scan);
    if vk == 0 {
        return Typed::Nothing;
    }
    let key = Stroke { vk, scan, state };
    let (n, alone) = layout.translate(&key, false);
    // An accent waits through keys that type nothing: the Shift of the
    // capital it goes on is one. Given to Windows with such a key, it
    // would stay in Windows' memory and spoil what is typed after.
    if n == 0 {
        return Typed::Nothing;
    }
    let dead = lock(slot).dead.take();
    let text = match (dead, n < 0) {
        (None, true) => {
            lock(slot).dead = Some(key);
            return Typed::Dead;
        }
        // Two accents: both, as Windows types them.
        (Some(dead), true) => layout.translate(&dead, false).1 + &alone,
        (None, false) => alone,
        (Some(dead), false) => {
            // The accent, then this key, through Windows' memory: it
            // makes "á" or, for keys without one, the accent and the key.
            layout.translate(&dead, true);
            let (n, text) = layout.translate(&key, true);
            if n < 0 {
                // Some layouts make another accent of the two. Windows
                // keeps it: take it out again.
                let space = Stroke { vk: u32::from(VK_SPACE.0), scan: 0x39, state: [0; 256] };
                for _ in 0..4 {
                    if layout.translate(&space, true).0 >= 0 {
                        break;
                    }
                }
            }
            text
        }
    };
    // Control characters are keys: Enter, Backspace, Tab, Esc.
    match text.find(char::is_control) {
        None => Typed::Text(text),
        Some(0) => Typed::Nothing,
        Some(end) => Typed::Before(text[..end].to_owned()),
    }
}

impl Window {
    /// How the connection is doing, in the notch and, if the person keeps
    /// them there, in the stats; the notch offers to keep them while there
    /// is a connection to show.
    fn show_signal(&self) {
        let (signal, pinned) = {
            let slot = lock(&self.slot);
            (slot.signal.clone(), slot.pinned)
        };
        self.notch.set_pin(signal.is_some().then_some(pinned));
        self.notch.set_signal(signal.clone());
        self.stats.set_pinned(pinned);
        self.stats.set_signal(signal);
    }

    fn sink(&self) -> Option<InputSink> {
        lock(&self.slot).input.clone()
    }

    /// Shows the pointer standing in for the other computer's, or none
    /// while that one is in the picture.
    fn set_pointer(&self) {
        let pointer = if self.game.is_some() { None } else { lock(&self.slot).pointer };
        let id = pointer.map(|shape| match shape {
            PointerShape::Arrow => IDC_ARROW,
            PointerShape::Text => IDC_IBEAM,
            PointerShape::Hand => IDC_HAND,
            PointerShape::Wait => IDC_WAIT,
            PointerShape::Busy => IDC_APPSTARTING,
            PointerShape::Cross => IDC_CROSS,
            PointerShape::ResizeUpDown => IDC_SIZENS,
            PointerShape::ResizeLeftRight => IDC_SIZEWE,
            PointerShape::ResizeDiagonal => IDC_SIZENWSE,
            PointerShape::ResizeOtherDiagonal => IDC_SIZENESW,
            PointerShape::Move => IDC_SIZEALL,
            PointerShape::NotAllowed => IDC_NO,
            PointerShape::Help => IDC_HELP,
        });
        // SAFETY: shared system pointers.
        unsafe { SetCursor(id.and_then(|id| LoadCursorW(None, id).ok())) };
    }

    fn send(&mut self, event: InputEvent) {
        send_input(&self.slot, event);
    }

    fn start_game(&mut self) {
        if self.game.is_some() || self.sink().is_none() || self.size.is_none() || !self.status.text().is_empty() {
            return;
        }
        // A click on the non-activating tab can be the first click here.
        // SAFETY: the user just selected Game on this viewer.
        unsafe {
            let _ = SetForegroundWindow(self.hwnd);
        }
        let Some(mouse) = GameMouse::start(self.hwnd, self.picture, TIMER_GAME) else {
            trace("game mouse unavailable".into());
            return;
        };
        self.stop_crossing();
        self.pointer = None;
        let owner = self.hwnd.0 as isize;
        reset_input(&self.slot, |s| {
            if s.input.is_some() {
                s.game = Some(Arc::new(move || {
                    // SAFETY: the viewer owns the mouse and releases it.
                    unsafe {
                        let _ = PostMessageW(Some(HWND(owner as *mut _)), WM_END_GAME, WPARAM(0), LPARAM(0));
                    }
                }));
            }
        });
        self.game = Some(mouse);
        self.notch.set_game(Some(true));
        self.set_pointer();
    }

    fn end_game(&mut self) {
        if self.game.is_some() {
            self.release();
        }
    }

    /// Lets go of every key and button on the other side.
    fn release(&mut self) {
        release_input(&self.slot);
        if self.game.take().is_some() {
            self.pointer = None;
            self.notch.set_game(self.sink().map(|_| false));
            // SAFETY: avoid changing the cursor in the next application.
            if unsafe { GetForegroundWindow() } == self.hwnd {
                self.set_pointer();
            }
        }
        // SAFETY: harmless when we don't have the mouse.
        unsafe {
            let _ = ReleaseCapture();
        }
    }

    fn activated(&mut self, active: bool) {
        self.stop_crossing();
        if active {
            lock(&self.slot).muted = Held::default();
            // A fresh hook, in case Windows quietly took the old one off
            // (it does, with hooks it thinks too slow). It also reads Caps
            // Lock again.
            if let Some(keys) = KeyThread::start(self.hwnd, self.slot.clone()) {
                self.keys = Some(keys);
            }
        } else {
            self.release();
        }
    }

    /// The keyboard hook never saw `what` came to the window: it is gone.
    /// Sets it again.
    fn hook_again(&mut self, what: &str) {
        trace(format!("the keyboard hook missed {what}: setting it again"));
        if let Some(keys) = KeyThread::start(self.hwnd, self.slot.clone()) {
            self.keys = Some(keys);
        }
    }

    /// A key that came to the window as a message, so the hook let it
    /// through and Windows saw it too.
    fn key_message(&mut self, scan: u32, extended: bool, pressed: bool) -> Option<LRESULT> {
        let (seen, sending) = {
            let s = lock(&self.slot);
            (s.down.contains_key(&key_id(scan, extended)), s.input.is_some())
        };
        // One the hook left for this computer on purpose.
        if seen && self.keys.is_some() {
            return None;
        }
        if pressed && sending {
            // Keep Windows from acting on the Windows key when it's let go.
            if extended && matches!(scan, 0x5B | 0x5C) {
                mask_windows_key();
            }
            self.hook_again("a key");
        }
        key(&self.slot, scan, extended, pressed, "window").then_some(LRESULT(0))
    }

    /// The picture window's size.
    fn picture_size(&self) -> (i32, i32) {
        let mut r = RECT::default();
        // SAFETY: our own window.
        unsafe {
            let _ = GetClientRect(self.picture, &mut r);
        }
        (r.right - r.left, r.bottom - r.top)
    }

    /// Where the pointer is now, in the picture window (outside it while
    /// a drag holds the mouse).
    fn pointer_now(&self) -> Option<(i32, i32)> {
        let mut p = POINT::default();
        // SAFETY: plain queries.
        unsafe {
            (GetCursorPos(&mut p).is_ok() && ScreenToClient(self.picture, &mut p).as_bool()).then_some((p.x, p.y))
        }
    }

    /// Where point `at` of the picture window is, 0 to 65535 both ways.
    fn spot(&self, (x, y): (i32, i32)) -> (u16, u16) {
        let (w, h) = self.picture_size();
        let scale = |v: i32, size: i32| {
            let last = (size - 1).max(1);
            (i64::from(v.clamp(0, last)) * 65535 / i64::from(last)) as u16
        };
        (scale(x, w), scale(y, h))
    }

    fn pointer_to(&mut self, lparam: LPARAM) {
        // Includes the implicit positioning before button events.
        if self.game.is_some() {
            return;
        }
        let mut at = (i32::from(lparam.0 as u16 as i16), i32::from((lparam.0 >> 16) as u16 as i16));
        // Just after a drag went on to another monitor, a move from
        // before may still come: it would land back on the edge there.
        if self.crossed.is_some_and(|t| t.elapsed() < LANDING)
            && let Some(now) = self.pointer_now()
        {
            at = now;
        }
        let (x, y) = self.spot(at);
        if self.pointer != Some((x, y)) {
            self.pointer = Some((x, y));
            self.send(InputEvent::MouseTo { x, y });
        }
        self.feel_edge(at);
    }

    /// The monitor a drag at `at` goes on to if it rests there, if any.
    fn beyond(&self, at: (i32, i32)) -> Option<(usize, (f64, f64))> {
        let dragging = {
            let s = lock(&self.slot);
            s.held.buttons() > 0 && s.pick.is_some()
        };
        if !dragging {
            return None;
        }
        crossing(&self.monitors, self.showing, at, self.picture_size())
    }

    /// Starts waiting for a drag that came against an edge with another
    /// monitor beyond it, or stops when it left.
    fn feel_edge(&mut self, at: (i32, i32)) {
        let goes = self.beyond(at).map(|(to, _)| to);
        if goes == self.crossing {
            return;
        }
        self.crossing = goes;
        // SAFETY: our own window's timer.
        unsafe {
            if goes.is_some() {
                let again = self.crossed.map_or(Duration::ZERO, |t| CROSS_AGAIN_AFTER.saturating_sub(t.elapsed()));
                SetTimer(Some(self.hwnd), TIMER_CROSS, CROSS_AFTER.max(again).as_millis() as u32, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_CROSS);
            }
        }
    }

    fn stop_crossing(&mut self) {
        if self.crossing.take().is_some() {
            // SAFETY: our own window's timer.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_CROSS);
            }
        }
    }

    /// The drag rested against the edge: it goes on to the monitor beyond,
    /// coming in where it went out, and the pointer here with it.
    fn cross(&mut self) {
        let Some(to) = self.crossing.take() else { return };
        // SAFETY: our own window's timer.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_CROSS);
        }
        let Some(at) = self.pointer_now() else { return };
        let pick = lock(&self.slot).pick.clone();
        let (Some(pick), Some((again, (fx, fy)))) = (pick, self.beyond(at)) else { return };
        if again != to {
            return;
        }
        trace(format!("a drag goes on from monitor {} to {to}", self.showing));
        pick(to);
        self.showing = to;
        self.crossed = Some(Instant::now());
        self.notch.set_monitors(self.monitors.clone(), to, true);
        let (w, h) = self.picture_size();
        let landing = ((fx * f64::from(w)) as i32, (fy * f64::from(h)) as i32);
        // Over there first, after the monitor asked for: input waits
        // there until it shows.
        let (x, y) = self.spot(landing);
        self.pointer = Some((x, y));
        self.send(InputEvent::MouseTo { x, y });
        let mut p = POINT { x: landing.0, y: landing.1 };
        // SAFETY: our own window; moving the pointer this computer shows.
        unsafe {
            if ClientToScreen(self.picture, &mut p).as_bool() {
                let _ = SetCursorPos(p.x, p.y);
            }
        }
    }

    fn button(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) {
        // A click brings the window to the front; take the keyboard even if
        // Windows didn't say so.
        if self.keys.is_none() {
            self.activated(true);
        }
        self.pointer_to(lparam);
        let (button, pressed) = match msg {
            WM_LBUTTONDOWN => (MouseButton::Left, true),
            WM_LBUTTONUP => (MouseButton::Left, false),
            WM_RBUTTONDOWN => (MouseButton::Right, true),
            WM_RBUTTONUP => (MouseButton::Right, false),
            WM_MBUTTONDOWN => (MouseButton::Middle, true),
            WM_MBUTTONUP => (MouseButton::Middle, false),
            _ => {
                let button = if (wparam.0 >> 16) & 0xFFFF == 1 { MouseButton::Back } else { MouseButton::Forward };
                (button, msg == WM_XBUTTONDOWN)
            }
        };
        let before = lock(&self.slot).held.buttons();
        self.send(InputEvent::MouseButton { button, pressed });
        // Keep getting the mouse while a button is down, even outside.
        // SAFETY: our own window.
        unsafe {
            let now = lock(&self.slot).held.buttons();
            if before == 0 && now > 0 {
                SetCapture(self.picture);
            } else if before > 0 && now == 0 {
                let _ = ReleaseCapture();
            }
        }
        if lock(&self.slot).held.buttons() == 0 {
            self.stop_crossing();
        }
    }

    fn refresh_status(&mut self) {
        let visible = self.status.text().is_empty() && self.size.is_some();
        if !visible {
            self.end_game();
        }
        // SAFETY: hide the child so the parent can paint the message in GDI
        // even when no D3D device or swap chain could be created.
        unsafe {
            let _ = ShowWindow(self.picture, if visible { SW_SHOWNA } else { SW_HIDE });
            let _ = InvalidateRect(Some(self.hwnd), None, true);
        }
    }

    fn update(&mut self) {
        let (frame, changed) = self.status.take_update(&mut lock(&self.slot));
        if changed {
            self.refresh_status();
        }
        let Some(mut frame) = frame else {
            return;
        };
        if !self.status.remote.is_empty() {
            (frame.done)(false);
            return;
        }
        let first = self.size.is_none();
        let result = self.draw(&frame.image).or_else(|error| {
            // Drop every reference to the old flip chain before recreating it.
            // Re-submit this very picture if it survived the device change.
            self.release_gpu();
            if frame.retries != 0 {
                return Err(error);
            }
            if let VideoFrame::Gpu(f) = &frame.image {
                frame.image = VideoFrame::Cpu(f.to_cpu().map_err(|_| error)?);
            }
            self.draw(&frame.image)
        });
        let submitted = result.is_ok();
        let changed = self.status.complete(submitted);
        if let Err(e) = &result {
            self.release_gpu();
            if changed {
                trace(format!("could not present a picture: {e}"));
            }
            // SAFETY: wait half a second before the next recovery attempt. If a
            // timer can't be allocated, don't leave a frame stuck in the slot.
            if unsafe { SetTimer(Some(self.hwnd), TIMER_DISPLAY, 500, None) } == 0 {
                self.status.cooling_down = false;
            }
        }
        if changed || (first && submitted) {
            self.refresh_status();
        }
        frame.finish(&self.slot, result.ok(), self.status.cooling_down);
    }

    fn release_gpu(&mut self) {
        if let Some(mut gpu) = self.gpu.take() {
            gpu.swap = None;
            // SAFETY: flush deferred DXGI destruction; do not ClearState on
            // a context shared by the decoder and other windows.
            unsafe { gpu.context.Flush() };
        }
    }

    fn draw(&mut self, frame: &VideoFrame) -> windows::core::Result<Duration> {
        let r = main_screen();
        let screen = ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32);
        let (width, height) = match frame {
            VideoFrame::Cpu(f) => crate::screen::enlarged_size(f, screen),
            VideoFrame::Gpu(f) => {
                // SAFETY: the decoder sample is leased through submission.
                let device = unsafe { f.texture.GetDevice()? };
                if self.gpu.as_ref().is_none_or(|gpu| gpu.device != device) {
                    self.release_gpu();
                    self.gpu = Some(Gpu::from_decoder(device)?);
                }
                video_size((f.width, f.height), screen)
            }
        };
        if self.gpu.is_none() {
            self.gpu = Some(Gpu::new()?);
        }
        let gpu = self.gpu.as_mut().expect("just made");
        // SAFETY: the swap chain belongs to this window and is accessed
        // only by its thread; the back buffer isn't cached across resizes.
        let present = unsafe {
            let swap = match gpu.swap.clone() {
                Some((swap, w, h)) if (w, h) == (width, height) => swap,
                Some((swap, _, _)) => {
                    swap.ResizeBuffers(2, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))?;
                    gpu.swap = Some((swap.clone(), width, height));
                    swap
                }
                None => {
                    let swap = gpu.swap_chain(self.picture, width, height)?;
                    gpu.swap = Some((swap.clone(), width, height));
                    swap
                }
            };
            let back: ID3D11Texture2D = swap.GetBuffer(0)?;
            let size = (width, height);
            match frame {
                VideoFrame::Gpu(f) if gpu.blit(f, &back, size) => {}
                VideoFrame::Gpu(f) => gpu.upload(&f.to_cpu().map_err(|_| E_FAIL)?, &back, size)?,
                VideoFrame::Cpu(f) => gpu.upload(f, &back, size)?,
            }
            // Time in DXGI only. Success means submission, not physical scanout.
            let start = Instant::now();
            swap.Present(0, DXGI_PRESENT(0)).ok()?;
            start.elapsed()
        };
        if self.size != Some((width, height)) {
            self.size = Some((width, height));
            self.layout();
        }
        Ok(present)
    }

    /// Puts everything in the window where it goes, at its size and scale.
    fn place(&self) {
        self.layout();
        self.notch.place();
        self.stats.place();
    }

    /// Fits the picture in the window, keeping its shape.
    fn layout(&self) {
        let Some((w, h)) = self.size else { return };
        let mut r = RECT::default();
        // SAFETY: our own windows.
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
            let (cw, ch) = (f64::from(r.right - r.left), f64::from(r.bottom - r.top));
            let scale = (cw / f64::from(w)).min(ch / f64::from(h));
            let (dw, dh) = ((f64::from(w) * scale).round() as i32, (f64::from(h) * scale).round() as i32);
            let _ = MoveWindow(self.picture, (cw as i32 - dw) / 2, (ch as i32 - dh) / 2, dw, dh, false);
        }
    }

    fn paint(&self) {
        // SAFETY: painting our own window between BeginPaint and EndPaint.
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(self.hwnd, &mut ps);
            let mut r = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut r);
            FillRect(dc, &r, HBRUSH(GetStockObject(BLACK_BRUSH).0));
            let status = self.status.text();
            if !status.is_empty() {
                let font = CreateFontW(
                    -(r.bottom - r.top) / 30,
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    DEFAULT_PITCH.0 as u32,
                    w!("Segoe UI"),
                );
                let old = SelectObject(dc, HGDIOBJ(font.0));
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(0x00C8_C8C8));
                let mut text: Vec<u16> = status.encode_utf16().collect();
                DrawTextW(dc, &mut text, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                SelectObject(dc, old);
                let _ = DeleteObject(HGDIOBJ(font.0));
            }
            let _ = EndPaint(self.hwnd, &ps);
        }
    }
}

fn video_size(source: (u32, u32), screen: (u32, u32)) -> (u32, u32) {
    let (w, h) = (f64::from(source.0), f64::from(source.1));
    let scale = (f64::from(screen.0) / w).min(f64::from(screen.1) / h);
    if scale <= 0.0 || !scale.is_finite() {
        return source;
    }
    ((w * scale).round().max(1.0) as u32, (h * scale).round().max(1.0) as u32)
}

impl Gpu {
    fn new() -> windows::core::Result<Self> {
        let mut device = None;
        let mut context = None;
        // SAFETY: valid out-pointers.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        Ok(Self::on_device(device.ok_or(E_FAIL)?, context.ok_or(E_FAIL)?, None))
    }

    fn from_decoder(device: ID3D11Device) -> windows::core::Result<Self> {
        // SAFETY: codec devices enable multithread protection before use.
        let context = unsafe { device.GetImmediateContext()? };
        let shared = context.cast()?;
        Ok(Self::on_device(device, context, Some(shared)))
    }

    fn on_device(device: ID3D11Device, context: ID3D11DeviceContext, shared: Option<ID3D11Multithread>) -> Self {
        Self {
            device,
            context,
            shared,
            swap: None,
            scaler: None,
            software_scale: false,
            video: None,
            failed_video: None,
        }
    }

    fn blit(&mut self, f: &GpuFrame, back: &ID3D11Texture2D, target: (u32, u32)) -> bool {
        let source = (f.width, f.height);
        if self.failed_video == Some((source, target)) {
            return false;
        }
        let result = (|| {
            if self.video.as_ref().is_none_or(|v| v.source != source || v.target != target) {
                self.video = Some(Processor::new(&self.device, source, target, Conversion::ToBgra)?);
            }
            self.video.as_ref().unwrap().blit(&f.texture, f.subresource, back)
        })();
        if let Err(e) = result {
            self.failed_video = Some((source, target));
            eprintln!("otherdesk: GPU video conversion unavailable, using CPU: {e}");
            return false;
        }
        true
    }

    fn upload(&mut self, frame: &Frame, back: &ID3D11Texture2D, size: (u32, u32)) -> windows::core::Result<()> {
        let (width, height) = size;
        let pixels = u64::from(frame.width) * u64::from(frame.height);
        if pixels == 0 || pixels.checked_mul(4) != Some(frame.bgra.len() as u64) {
            return Err(E_FAIL.into());
        }
        if width > frame.width && height > frame.height && !self.software_scale {
            match self.upscale(frame, back, size) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    eprintln!("otherdesk: GPU enlargement unavailable, using CPU: {e}");
                    self.software_scale = true;
                    self.scaler = None;
                }
            }
        }
        let scaled;
        let picture = if size == (frame.width, frame.height) {
            frame
        } else {
            scaled = crate::screen::resize(frame, width, height);
            &scaled
        };
        // SAFETY: tightly packed BGRA for the entire back buffer.
        unsafe { self.context.UpdateSubresource(back, 0, None, picture.bgra.as_ptr().cast(), width * 4, 0) };
        Ok(())
    }

    fn upscale(&mut self, frame: &Frame, target: &ID3D11Texture2D, size: (u32, u32)) -> windows::core::Result<()> {
        if self.scaler.is_none() {
            self.scaler = Some(scale::Scaler::new(&self.device)?);
        }
        // Binding shader state and drawing must be atomic against another
        // window using this same immediate context, not just each API call.
        let _guard = self.shared.as_ref().map(super::capture::video::enter);
        self.scaler.as_mut().unwrap().draw(&self.device, &self.context, frame, target, size)
    }

    /// A swap chain the size of the picture; the window it draws in is
    /// sized to fit, and Windows stretches it smoothly.
    fn swap_chain(&self, hwnd: HWND, width: u32, height: u32) -> windows::core::Result<IDXGISwapChain1> {
        // SAFETY: plain DXGI calls.
        unsafe {
            let factory: IDXGIFactory2 = self.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap = factory.CreateSwapChainForHwnd(&self.device, hwnd, &desc, None, None)?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            Ok(swap)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    };
    use windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow;

    use super::*;
    use crate::win32::keymap::usage;

    fn pending(width: u32) -> PendingFrame {
        PendingFrame { image: VideoFrame::Cpu(Frame::new(width, 1)), done: Box::new(|_| {}), retries: 0 }
    }

    #[test]
    fn stream_static_picture_retries_without_another_frame_or_completion() {
        let mut display = DisplayStatus::default();
        let slot = Mutex::new(Slot::default());
        let (tx, rx) = mpsc::channel();
        let frame = PendingFrame { done: Box::new(move |ok| tx.send(ok).unwrap()), ..pending(11) };
        display.complete(false);
        frame.finish(&slot, None, display.cooling_down);
        assert!(display.take_update(&mut lock(&slot)).0.is_none());
        assert!(rx.try_recv().is_err());
        assert!(!lock(&slot).take_keyframe_request());

        // The timer opens the gate without a new arrival or a status change.
        display.cooling_down = false;
        let retry = display.take_update(&mut lock(&slot)).0.unwrap();
        assert!(matches!(retry.image, VideoFrame::Cpu(Frame { width: 11, .. })));
        assert!(!display.text().is_empty());
        display.complete(true);
        retry.finish(&slot, Some(Duration::from_millis(2)), false);
        assert!(display.text().is_empty());
        assert!(lock(&slot).frame.is_none());
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [true]);
    }

    #[test]
    fn stream_exhausted_retries_request_a_keyframe_once_until_success() {
        let slot = Arc::new(Mutex::new(Slot::default()));
        let (tx, rx) = mpsc::channel();
        let watched = slot.clone();
        let mut frame = PendingFrame {
            done: Box::new(move |ok| tx.send((ok, lock(&watched).take_keyframe_request())).unwrap()),
            ..pending(1)
        };
        for _ in 0..DISPLAY_RETRIES {
            frame.finish(&slot, None, true);
            assert!(rx.try_recv().is_err());
            frame = lock(&slot).frame.take().unwrap();
        }
        frame.finish(&slot, None, true);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(false, true)]);
        assert!(lock(&slot).frame.is_none());
        assert!(!lock(&slot).take_keyframe_request());
        // No timer available: a new failure in the same episode is terminal,
        // but the keyframe it requested must not trigger an endless exchange.
        pending(2).finish(&slot, None, false);
        assert!(!lock(&slot).take_keyframe_request());
        pending(3).finish(&slot, Some(Duration::from_millis(1)), false);
        pending(4).finish(&slot, None, false);
        let other = slot.clone();
        assert!(!std::thread::spawn(move || lock(&other).take_keyframe_request()).join().unwrap());
        assert!(lock(&slot).take_keyframe_request());
    }

    #[test]
    fn stream_hidden_or_superseded_picture_neither_retries_nor_requests_a_keyframe() {
        let slot = Mutex::new(Slot { frame: Some(pending(2)), ..Default::default() });
        pending(1).finish(&slot, None, true);
        let newer = lock(&slot).frame.take().unwrap();
        assert!(matches!(newer.image, VideoFrame::Cpu(Frame { width: 2, .. })));
        assert!(!lock(&slot).take_keyframe_request());
        lock(&slot).status = Some("Host locked".into());
        newer.finish(&slot, None, true);
        assert!(lock(&slot).frame.is_none());
        assert!(!lock(&slot).take_keyframe_request());
    }

    #[test]
    fn stream_display_error_prefers_new_frames_and_clears_on_first_success() {
        let mut display = DisplayStatus::default();
        let mut slot = Slot::default();
        assert!(display.complete(false));
        assert!(!display.text().is_empty());
        assert!(display.remote.is_empty());
        // After a terminal failure there is nothing for the timer to replay.
        display.cooling_down = false;
        assert!(display.take_update(&mut slot).0.is_none());
        slot.frame = Some(pending(1));
        assert!(display.take_update(&mut slot).0.is_some());
        assert!(!display.complete(false), "persistent errors must not repeatedly invalidate the window");

        slot.frame = Some(pending(2));
        assert!(display.take_update(&mut slot).0.is_none());
        assert!(slot.frame.replace(pending(3)).is_some());
        display.cooling_down = false;
        let next = display.take_update(&mut slot).0.unwrap();
        assert!(matches!(next.image, VideoFrame::Cpu(Frame { width: 3, .. })));
        assert!(display.complete(true));
        assert!(display.text().is_empty());
        assert!(!display.complete(true));
    }

    #[test]
    fn stream_remote_status_precedes_local_error_without_clearing_it() {
        let mut display = DisplayStatus::default();
        display.complete(false);
        let local = display.text().to_owned();
        let mut slot = Slot { status: Some("Host locked".into()), frame: Some(pending(1)), ..Default::default() };
        let (discard, changed) = display.take_update(&mut slot);
        assert!(changed && discard.is_some());
        assert_eq!(display.text(), "Host locked");
        slot.status = Some(String::new());
        let (frame, changed) = display.take_update(&mut slot);
        assert!(changed && frame.is_none());
        assert_eq!(display.text(), local);
        display.cooling_down = false;
        slot.frame = Some(pending(2));
        assert!(display.take_update(&mut slot).0.is_some());
        assert!(display.complete(true));
        assert_eq!(display.text(), "");
    }

    #[test]
    fn stream_video_keeps_the_aspect_ratio() {
        assert_eq!(video_size((1280, 720), (1920, 1200)), (1920, 1080));
        assert_eq!(video_size((1080, 1920), (1920, 1080)), (608, 1080));
        assert_eq!(video_size((3840, 2160), (1920, 1080)), (1920, 1080));
        assert_eq!(video_size((1280, 720), (0, 0)), (1280, 720));
    }

    /// Off-screen only: exercises the installed driver's two video processor
    /// directions, scaling, a nonzero decoder array slice and visible crop.
    #[test]
    #[ignore = "requires a D3D11 video device with BGRA/NV12 conversion"]
    fn stream_gpu_offscreen() -> windows::core::Result<()> {
        use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
        let device = super::super::codec::video_device().unwrap();
        let mut gpu = Gpu::from_decoder(device.clone())?;
        let make = |w, h, format, count| -> windows::core::Result<ID3D11Texture2D> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: count,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut texture = None;
            // SAFETY: valid descriptor and output pointer, no initial data.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
            Ok(texture.unwrap())
        };
        let src = make(1280, 720, DXGI_FORMAT_B8G8R8A8_UNORM, 1)?;
        let nv12 = make(640, 360, DXGI_FORMAT_NV12, 1)?;
        let array = make(640, 360, DXGI_FORMAT_NV12, 2)?;
        let back = make(960, 528, DXGI_FORMAT_B8G8R8A8_UNORM, 1)?;
        let processor = Processor::new(&device, (1280, 720), (640, 360), Conversion::ToNv12)?;
        let mut frame = Frame::filled(1280, 720, [24, 67, 225, 255]);
        for line in frame.bgra.as_chunks_mut::<{ 1280 * 4 }>().0 {
            for pixel in line[640 * 4..].as_chunks_mut::<4>().0 {
                *pixel = [210, 120, 12, 255];
            }
        }
        frame.bgra[704 * 1280 * 4..].fill(255);
        gpu.upload(&frame, &src, (1280, 720))?;
        processor.blit(&src, 0, &nv12)?;
        // Check against the CPU matrix too: a round trip through two
        // processors using the same wrong color space could otherwise pass.
        let cpu = GpuFrame::new(nv12.clone(), 0, 640, 360).to_cpu().unwrap();
        let at = (180 * 640 + 160) * 4;
        assert!(cpu.bgra[at..at + 3].iter().zip([24, 67, 225]).all(|(a, b)| a.abs_diff(b) <= 6));
        // SAFETY: both NV12 surfaces have the same dimensions, slice 1 exists.
        unsafe { gpu.context.CopySubresourceRegion(&array, 1, 0, 0, 0, &nv12, 0, None) };
        let decoded = GpuFrame::new(array, 1, 640, 352);
        assert!(gpu.blit(&decoded, &back, (960, 528)));
        let got = GpuFrame::new(back, 0, 960, 528).to_cpu().unwrap();
        for (x, y, expected) in [(240, 270, [24, 67, 225]), (720, 524, [210, 120, 12])] {
            let offset = (y * 960 + x) * 4;
            let actual = &got.bgra[offset..offset + 3];
            assert!(actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 6), "{actual:?} != {expected:?}");
        }
        // A failed draw with no CPU fallback must return the DXVA slice
        // before requesting another picture, rather than pinning it on a timer.
        let lease = Arc::new(());
        let released = Arc::downgrade(&lease);
        let slot = Mutex::new(Slot::default());
        let lost = PendingFrame {
            image: VideoFrame::Gpu(decoded.with_lease(lease)),
            done: Box::new(move |ok| assert!(!ok && released.upgrade().is_none())),
            retries: 0,
        };
        lost.finish(&slot, None, true);
        assert!(lock(&slot).frame.is_none());
        assert!(lock(&slot).take_keyframe_request());
        Ok(())
    }

    #[test]
    fn game_keys_stay_down_until_released_including_printable_keys() {
        let (tx, rx) = mpsc::channel();
        let slot = Mutex::new(Slot {
            input: Some(Arc::new(move |e| tx.send(e).unwrap())),
            game: Some(Arc::new(|| panic!("unexpected exit"))),
            ..Default::default()
        });
        for (scan, usage) in [(0x11, 0x1A), (0x1E, 4), (0x1F, 0x16), (0x20, 7), (0x39, 0x2C)] {
            assert!(key(&slot, scan, false, true, "test"));
            assert!(key(&slot, scan, false, true, "repeat"));
            assert!(lock(&slot).held.has_key(usage));
            assert!(key(&slot, scan, false, false, "test"));
            assert_eq!(
                rx.try_iter().collect::<Vec<_>>(),
                [InputEvent::Key { usage, pressed: true }, InputEvent::Key { usage, pressed: false },]
            );
        }
        assert!(lock(&slot).held.is_empty());
    }

    #[test]
    fn f8_exits_locally_releases_chords_and_blocks_repeats_until_key_up() {
        let (tx, rx) = mpsc::channel();
        let (exit, requested) = mpsc::channel();
        let slot = Mutex::new(Slot {
            input: Some(Arc::new(move |e| tx.send(e).unwrap())),
            game: Some(Arc::new(move || exit.send(()).unwrap())),
            ..Default::default()
        });
        key(&slot, 0x2A, false, true, "shift");
        key(&slot, 0x11, false, true, "W");
        send_input(&slot, InputEvent::MouseButton { button: MouseButton::Right, pressed: true });
        key(&slot, 0x42, false, true, "F8");
        assert_eq!(requested.try_recv(), Ok(()));
        release_input(&slot);
        for scan in [0x42, 0x11, 0x2A] {
            key(&slot, scan, false, true, "repeat");
            key(&slot, scan, false, false, "up");
        }
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                InputEvent::Key { usage: usage::LEFT_SHIFT, pressed: true },
                InputEvent::Key { usage: 0x1A, pressed: true },
                InputEvent::MouseButton { button: MouseButton::Right, pressed: true },
                InputEvent::Key { usage: 0x1A, pressed: false },
                InputEvent::Key { usage: usage::LEFT_SHIFT, pressed: false },
                InputEvent::MouseButton { button: MouseButton::Right, pressed: false },
            ]
        );
        assert!(lock(&slot).held.is_empty());
        assert!(lock(&slot).muted.is_empty());
        // In desktop mode F8 belongs to the peer again.
        key(&slot, 0x42, false, true, "F8");
        assert_eq!(rx.try_recv(), Ok(InputEvent::Key { usage: usage::F8, pressed: true }));
    }

    #[test]
    fn replacing_the_stream_releases_only_the_old_peer_and_discards_late_motion() {
        let (tx, rx) = mpsc::channel();
        let (next, events) = mpsc::channel();
        let slot = Mutex::new(Slot {
            input: Some(Arc::new(move |e| tx.send(e).unwrap())),
            game: Some(Arc::new(|| {})),
            ..Default::default()
        });
        key(&slot, 0x11, false, true, "W");
        reset_input(&slot, |s| s.input = Some(Arc::new(move |e| next.send(e).unwrap())));
        send_input(&slot, InputEvent::MouseMove { dx: 8, dy: 2 });
        key(&slot, 0x11, false, false, "up");
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [InputEvent::Key { usage: 0x1A, pressed: true }, InputEvent::Key { usage: 0x1A, pressed: false },]
        );
        assert!(events.try_recv().is_err());
        assert!(lock(&slot).game.is_none());
    }

    /// A few keys of the Brazilian ABNT2 layout, with the memory for accents
    /// Windows has: every key translated while it holds one gets it, and one
    /// that types something takes it.
    #[derive(Default)]
    struct Abnt(RefCell<Option<char>>);

    impl Layout for Abnt {
        fn vk(&self, scan: u32) -> u32 {
            scan
        }

        fn translate(&self, key: &Stroke, remember: bool) -> (i32, String) {
            let shift = key.state[usize::from(VK_SHIFT.0)] != 0;
            let alt_gr = key.state[usize::from(VK_RMENU.0)] != 0;
            let c = match (key.scan, alt_gr) {
                (0x10, true) => '/',
                (_, true) => return (0, String::new()),
                (0x1A, _) => '´',
                (0x28, _) => '~',
                (0x10, _) => 'q',
                (0x12, _) => 'e',
                (0x16, _) => 'u',
                (0x1E, _) => 'a',
                (0x22, _) => 'g',
                (0x0E, _) => '\u{8}',
                (0x0F, _) => '\t',
                (0x1C, _) => '\r',
                (0x39, _) => ' ',
                _ => return (0, String::new()),
            };
            let c = if shift { c.to_ascii_uppercase() } else { c };
            let dead = matches!(c, '´' | '~');
            let before = *self.0.borrow();
            if remember {
                *self.0.borrow_mut() = (dead && before.is_none()).then_some(c);
            }
            let text = match (before, c) {
                (None, c) => c.to_string(),
                (Some('´'), 'a') => "á".into(),
                (Some('´'), 'A') => "Á".into(),
                (Some('´'), 'e') => "é".into(),
                (Some('~'), 'a') => "ã".into(),
                (Some(accent), ' ') => accent.to_string(),
                (Some(accent), c) => format!("{accent}{c}"),
            };
            if dead && before.is_none() { (-1, text) } else { (text.chars().count() as i32, text) }
        }
    }

    const SHIFT: u32 = 0x2A;
    const CTRL: u32 = 0x1D;
    const ALT_GR: u32 = 0xE038;
    const LEFT_ARROW: u32 = 0xE04B;
    const TAB: u32 = 0x0F;
    const ACUTE: u32 = 0x1A;
    const TILDE: u32 = 0x28;
    const Q: u32 = 0x10;
    const A: u32 = 0x1E;

    /// A keyboard typing in front of a viewer, and what the other computer
    /// gets.
    struct Typist {
        layout: Abnt,
        slot: Mutex<Slot>,
        got: mpsc::Receiver<InputEvent>,
    }

    impl Typist {
        fn new() -> Self {
            let (tx, got) = mpsc::channel();
            let input: InputSink = Arc::new(move |e| tx.send(e).unwrap());
            Typist { layout: Abnt::default(), slot: Mutex::new(Slot { input: Some(input), ..Default::default() }), got }
        }

        fn press(&self, scan: u32, pressed: bool) {
            key_on(&self.layout, &self.slot, scan & 0xFF, scan > 0xFF, pressed, "test");
        }

        /// Presses `scan` with `with` held down around it.
        fn tap(&self, with: &[u32], scan: u32) {
            with.iter().for_each(|&k| self.press(k, true));
            self.press(scan, true);
            self.press(scan, false);
            with.iter().rev().for_each(|&k| self.press(k, false));
        }

        fn events(&self) -> Vec<InputEvent> {
            self.got.try_iter().collect()
        }

        /// Only the text, once no accent is left in Windows' memory.
        fn text(&self) -> String {
            assert_eq!(*self.layout.0.borrow(), None, "an accent left in Windows' memory");
            let text = |e| if let InputEvent::Text(t) = e { Some(t) } else { None };
            self.events().into_iter().filter_map(text).collect()
        }
    }

    fn scan_key(scan: u32, pressed: bool) -> InputEvent {
        InputEvent::Key { usage: usage_of(scan as u16).unwrap(), pressed }
    }

    fn text(t: &str) -> InputEvent {
        InputEvent::Text(t.into())
    }

    #[test]
    fn an_accented_capital_leaves_later_typing_alone() {
        let t = Typist::new();
        t.tap(&[], ACUTE);
        t.tap(&[SHIFT], A);
        for scan in [0x22, 0x16, A, 0x39, ACUTE, 0x12, 0x39, 0x22, A] {
            t.tap(&[], scan);
        }
        assert_eq!(t.text(), "Água é ga");
    }

    #[test]
    fn an_accent_waits_through_keys_that_type_nothing() {
        let t = Typist::new();
        // Arrows, F1, and a Ctrl, a Shift and an AltGr let go of again.
        for scan in [LEFT_ARROW, 0x3B, CTRL, SHIFT, ALT_GR] {
            t.tap(&[], ACUTE);
            t.tap(&[], scan);
            t.tap(&[], A);
            assert_eq!(t.text(), "á", "{scan:#x}");
        }
        // The AltGr of a character it doesn't go on.
        t.tap(&[], ACUTE);
        t.tap(&[ALT_GR], Q);
        t.tap(&[], A);
        assert_eq!(t.text(), "´/a");
    }

    #[test]
    fn accents_that_go_on_nothing_come_out_themselves() {
        let t = Typist::new();
        for (keys, want) in [(vec![ACUTE, ACUTE, A], "´´a"), (vec![ACUTE, TILDE, A], "´~a"), (vec![ACUTE, 0x39], "´")]
        {
            keys.iter().for_each(|&k| t.tap(&[], k));
            assert_eq!(t.text(), want);
        }
        // Enter, Backspace and the number pad's 5 go as keys, after it.
        for scan in [0x1C, 0x0E, 0x4C] {
            t.tap(&[], ACUTE);
            t.tap(&[], scan);
            assert_eq!(t.events(), [text("´"), scan_key(scan, true), scan_key(scan, false)]);
            t.tap(&[], A);
            assert_eq!(t.text(), "a");
        }
        // A shortcut in between: gone.
        t.tap(&[], ACUTE);
        t.tap(&[CTRL], 0x2F);
        t.tap(&[], A);
        assert_eq!(t.text(), "a");
    }

    #[test]
    fn altgr_text_goes_with_no_alt_held_down_over_there() {
        let t = Typist::new();
        // Held down, it repeats.
        t.press(ALT_GR, true);
        t.press(ALT_GR, true);
        t.tap(&[], Q);
        t.press(ALT_GR, true);
        t.tap(&[], Q);
        t.press(ALT_GR, false);
        assert_eq!(t.events(), [text("/"), text("/")]);
        t.tap(&[SHIFT, ALT_GR], Q);
        t.tap(&[ALT_GR, SHIFT], Q);
        let shifted = [scan_key(SHIFT, true), text("/"), scan_key(SHIFT, false)];
        assert_eq!(t.events(), [shifted.clone(), shifted].concat());
    }

    #[test]
    fn right_alt_still_works_shortcuts_clicks_and_menus() {
        let t = Typist::new();
        t.tap(&[ALT_GR], TAB);
        let alt = |pressed| scan_key(ALT_GR, pressed);
        assert_eq!(t.events(), [alt(true), scan_key(TAB, true), scan_key(TAB, false), alt(false)]);
        // With Ctrl, before or after it.
        t.tap(&[CTRL, ALT_GR], 0x53);
        t.tap(&[ALT_GR, CTRL], 0x3B);
        let (ctrl, f1) = (|p| scan_key(CTRL, p), |p| scan_key(0x3B, p));
        let del = |p| scan_key(0x53, p);
        assert_eq!(
            t.events(),
            [
                [ctrl(true), alt(true), del(true), del(false), alt(false), ctrl(false)],
                [alt(true), ctrl(true), f1(true), f1(false), ctrl(false), alt(false)],
            ]
            .concat()
        );
        // Alone, it opens a menu.
        t.tap(&[], ALT_GR);
        assert_eq!(t.events(), [alt(true), alt(false)]);
        let click = |pressed| InputEvent::MouseButton { button: MouseButton::Left, pressed };
        t.press(ALT_GR, true);
        send_input(&t.slot, InputEvent::MouseTo { x: 1, y: 2 });
        send_input(&t.slot, click(true));
        send_input(&t.slot, click(false));
        // Let go of for text, and held again for the next key.
        t.tap(&[], Q);
        t.tap(&[], TAB);
        t.press(ALT_GR, false);
        assert_eq!(
            t.events(),
            [
                InputEvent::MouseTo { x: 1, y: 2 },
                alt(true),
                click(true),
                click(false),
                alt(false),
                text("/"),
                alt(true),
                scan_key(TAB, true),
                scan_key(TAB, false),
                alt(false),
            ]
        );
        assert!(lock(&t.slot).held.is_empty() && lock(&t.slot).altgr.is_none());
    }

    #[test]
    fn right_alt_is_a_plain_key_in_a_game_and_forgotten_on_leaving() {
        let t = Typist::new();
        t.press(ALT_GR, true);
        release_input(&t.slot);
        t.press(ALT_GR, false);
        assert_eq!(t.events(), []);
        lock(&t.slot).game = Some(Arc::new(|| {}));
        t.press(ALT_GR, true);
        t.press(ALT_GR, true);
        assert_eq!(t.events(), [scan_key(ALT_GR, true)]);
        t.tap(&[], Q);
        t.press(ALT_GR, false);
        assert_eq!(t.events(), [scan_key(Q, true), scan_key(Q, false), scan_key(ALT_GR, false)]);
        // Text a program types in the middle doesn't leave it down.
        t.press(ALT_GR, true);
        packet(&t.slot, u16::from(b'x'), true);
        t.press(ALT_GR, true);
        t.press(ALT_GR, false);
        let alt = |pressed| scan_key(ALT_GR, pressed);
        assert_eq!(t.events(), [alt(true), alt(false), text("x"), alt(true), alt(false)]);
    }

    #[test]
    fn text_programs_type_goes_as_text_whole() {
        let t = Typist::new();
        for unit in "çA🙂é".encode_utf16() {
            assert!(packet(&t.slot, unit, true));
            assert!(packet(&t.slot, unit, false));
        }
        assert_eq!(t.events(), [text("ç"), text("A"), text("🙂"), text("é")]);
        // Halves of characters whose other half never came.
        for unit in [0xDE42, 0xD83D, 0xD83D, 0xDE42, 0xD83D, 0x41, 0xDE42] {
            packet(&t.slot, unit, true);
        }
        assert_eq!(t.events(), [text("🙂"), text("A")]);
        // Nothing to send it to: it stays on this computer.
        lock(&t.slot).input = None;
        assert!(!packet(&t.slot, 0x41, true));
    }

    /// The window of a viewer, never shown, on the test's own thread.
    struct Hidden(HWND);

    impl Hidden {
        fn new(slot: Slot) -> Self {
            // SAFETY: a window of this thread's, closed when dropped.
            Hidden(unsafe { build("Otherdesk hidden test", false, Arc::new(Mutex::new(slot))) }.unwrap())
        }

        fn send(&self, msg: u32) {
            use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
            // SAFETY: a message to our own window, on its thread.
            unsafe { SendMessageW(self.0, msg, Some(WPARAM(0)), Some(LPARAM(0))) };
        }
    }

    impl Drop for Hidden {
        fn drop(&mut self) {
            // SAFETY: our own window.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
            WINDOW.with(|w| w.borrow_mut().take());
        }
    }

    #[test]
    fn a_display_change_lays_the_window_out_again() {
        use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
        let hidden = Hidden::new(Slot::default());
        let picture = WINDOW.with(|w| {
            let mut w = w.borrow_mut();
            let w = w.as_mut().unwrap();
            w.size = Some((400, 300));
            w.picture
        });
        let full = main_screen();
        let (fw, fh) = (full.right - full.left, full.bottom - full.top);
        for msg in [WM_DISPLAYCHANGE, WM_DPICHANGED] {
            let mut r = RECT::default();
            // SAFETY: our own windows, never shown.
            unsafe {
                // As it was on a smaller screen.
                MoveWindow(hidden.0, 0, 0, 200, 150, false).unwrap();
                GetClientRect(picture, &mut r).unwrap();
                assert_eq!((r.right, r.bottom), (200, 150));
                hidden.send(msg);
                GetWindowRect(hidden.0, &mut r).unwrap();
                assert_eq!(r, full);
                GetClientRect(picture, &mut r).unwrap();
            }
            let scale = (f64::from(fw) / 400.0).min(f64::from(fh) / 300.0);
            let want = ((400.0 * scale).round() as i32, (300.0 * scale).round() as i32);
            assert_eq!((r.right, r.bottom), want, "message {msg:#x}");
        }
    }

    #[test]
    fn leaving_the_desktop_lets_go_of_everything_outside_games_too() {
        let (tx, rx) = mpsc::channel();
        let mut slot = Slot { input: Some(Arc::new(move |e| tx.send(e).unwrap())), ..Default::default() };
        slot.held.track(&scan_key(SHIFT, true));
        slot.held.track(&InputEvent::MouseButton { button: MouseButton::Left, pressed: true });
        let hidden = Hidden::new(slot);
        hidden.send(WM_LEAVE_DESKTOP);
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [scan_key(SHIFT, false), InputEvent::MouseButton { button: MouseButton::Left, pressed: false }]
        );
    }

    /// Brings a test viewer to the front, as a click on it would.
    fn to_front(hwnd: HWND) {
        // SAFETY: plain Win32 calls on our own window.
        unsafe {
            // Windows lets a program take the front after a key press: an
            // Alt, marked as ours so no viewer takes it.
            let alt = |flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: 0x38,
                        dwFlags: KEYEVENTF_SCANCODE | flags,
                        dwExtraInfo: super::super::input::MARK,
                        ..Default::default()
                    },
                },
            };
            super::super::input::send(&[alt(Default::default()), alt(KEYEVENTF_KEYUP)]).unwrap();
            let _ = SetForegroundWindow(hwnd);
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(GetForegroundWindow(), hwnd, "Windows didn't let the test window come to the front");
        }
    }

    /// Opens a viewer, brings it to the front and presses A as a keyboard
    /// would (not marked as ours): the viewer must send it on and keep it
    /// from this computer. Ignored by default, since it takes the front:
    /// `cargo test -p otherdesk-platform -- --ignored keys_pressed`.
    #[test]
    #[ignore]
    fn keys_pressed_in_front_of_a_viewer_go_to_the_other_computer() {
        let viewer = WindowViewer::open("Otherdesk key test", None).unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        viewer.set_input(Some(Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        })));
        let hwnd = HWND(viewer.hwnd as *mut _);
        to_front(hwnd);
        let key = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wScan: 0x1E, dwFlags: flags, ..Default::default() } },
        };
        super::super::input::send(&[key(KEYEVENTF_SCANCODE), key(KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP)]).unwrap();
        // A, on this computer's layout, types an "a"; letting go of it
        // sends nothing.
        let got: Vec<InputEvent> = (0..2).filter_map(|_| rx.recv_timeout(Duration::from_millis(500)).ok()).collect();
        assert_eq!(got, [InputEvent::Text("a".into())]);
    }

    /// Like the test above, with an accent before the A: on a layout with
    /// dead keys (US-International, ABNT2) the viewer must send "á".
    /// `cargo test -p otherdesk-platform -- --ignored accents_pressed`.
    #[test]
    #[ignore]
    fn accents_pressed_in_front_of_a_viewer_go_to_the_other_computer() {
        let viewer = WindowViewer::open("Otherdesk accent test", None).unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        viewer.set_input(Some(Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        })));
        let hwnd = HWND(viewer.hwnd as *mut _);
        to_front(hwnd);
        let key = |scan: u16, flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wScan: scan, dwFlags: flags, ..Default::default() } },
        };
        // The accent key: apostrophe on US-International, tilde on ABNT2.
        let accent = 0x28;
        for (scan, up) in [(accent, false), (accent, true), (0x1E, false), (0x1E, true)] {
            let flags = if up { KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP } else { KEYEVENTF_SCANCODE };
            super::super::input::send(&[key(scan, flags)]).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        let got: Vec<InputEvent> = (0..4).filter_map(|_| rx.recv_timeout(Duration::from_millis(500)).ok()).collect();
        assert!(got.iter().any(|e| matches!(e, InputEvent::Text(t) if t == "á" || t == "ã")), "{got:?}");
    }

    /// Accents typed as keys that reach the window as messages (the hook
    /// missed them) must come out right every time, not doubled every other
    /// time: Windows must not keep an accent of its own besides the
    /// viewer's. Loads US-International for the window's thread.
    /// `cargo test -p otherdesk-platform -- --ignored accents_through`.
    #[test]
    #[ignore]
    fn accents_through_the_window_come_out_once() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{KLF_ACTIVATE, LoadKeyboardLayoutW};
        let viewer = WindowViewer::open("Otherdesk window accent test", None).unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        viewer.set_input(Some(Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        })));
        let hwnd = HWND(viewer.hwnd as *mut _);
        to_front(hwnd);
        // SAFETY: the layout for this thread; the window's follows it when
        // input languages are shared by every program, as by default.
        unsafe { LoadKeyboardLayoutW(w!("00020409"), KLF_ACTIVATE) }.unwrap();
        let post = |(scan, vk): (u32, usize), up: bool| {
            let lparam = 1 | (scan << 16) | if up { 0xC000_0000 } else { 0 };
            let msg = if up { WM_KEYUP } else { WM_KEYDOWN };
            // SAFETY: a message to our own window.
            unsafe { PostMessageW(Some(hwnd), msg, WPARAM(vk), LPARAM(lparam as i32 as isize)) }.unwrap();
            std::thread::sleep(Duration::from_millis(30));
        };
        let (apostrophe, a, space) = ((0x28, 0xDE), (0x1E, 0x41), (0x39, 0x20));
        for _ in 0..3 {
            for key in [apostrophe, a, apostrophe, space] {
                post(key, false);
                post(key, true);
            }
        }
        let got: Vec<InputEvent> = std::iter::from_fn(|| rx.recv_timeout(Duration::from_millis(500)).ok()).collect();
        let want: Vec<InputEvent> =
            (0..3).flat_map(|_| [InputEvent::Text("á".into()), InputEvent::Text("'".into())]).collect();
        assert_eq!(got, want);
    }

    /// Opens a viewer, brings it to the front and presses, as a keyboard
    /// would, shortcuts Windows acts on itself: all of them must go to the
    /// other computer and none act here (no Start menu, Run box, Task
    /// Manager, window switcher), so the viewer stays in front. (Made up
    /// like this, Ctrl+Shift+Esc reaches the hook; from a keyboard, its Esc
    /// doesn't.) Ignored by
    /// default, since it takes the front:
    /// `cargo test -p otherdesk-platform -- --ignored --test-threads=1 shortcuts`.
    #[test]
    #[ignore]
    fn shortcuts_in_front_of_a_viewer_go_only_to_the_other_computer() {
        let viewer = WindowViewer::open("Otherdesk shortcut test", None).unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        viewer.set_input(Some(Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        })));
        let hwnd = HWND(viewer.hwnd as *mut _);
        let key = |scancode: u16, up: bool| {
            let mut flags = KEYEVENTF_SCANCODE;
            if scancode > 0xFF {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if up {
                flags |= KEYEVENTF_KEYUP;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: KEYBDINPUT { wScan: scancode & 0xFF, dwFlags: flags, ..Default::default() } },
            }
        };
        let (ctrl, shift, alt, win, esc, tab, r, e) = (0x1D, 0x2A, 0x38, 0xE05B, 0x01, 0x0F, 0x13, 0x12);
        let shortcuts: [&[u16]; 9] = [
            &[win],
            &[win, r],
            &[win, tab],
            &[win, e],
            &[ctrl, shift, esc],
            &[ctrl, esc],
            &[alt, tab],
            &[alt, esc],
            &[ctrl, alt, tab],
        ];
        to_front(hwnd);
        for keys in shortcuts {
            let presses = keys.iter().map(|&k| key(k, false));
            let releases = keys.iter().rev().map(|&k| key(k, true));
            super::super::input::send(&presses.chain(releases).collect::<Vec<_>>()).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            // SAFETY: plain query.
            assert_eq!(unsafe { GetForegroundWindow() }, hwnd, "{keys:x?} acted on this computer too");
            let got: Vec<InputEvent> = rx.try_iter().collect();
            let want: Vec<InputEvent> = keys
                .iter()
                .map(|&k| (k, true))
                .chain(keys.iter().rev().map(|&k| (k, false)))
                .map(|(k, pressed)| InputEvent::Key { usage: usage_of(k).unwrap(), pressed })
                .collect();
            assert_eq!(got, want, "{keys:x?}");
        }
    }

    /// A keyboard layout for a test, taken away after unless the person
    /// uses it too.
    /// One at a time: Windows' memory of accents is the whole program's.
    struct TestLayout {
        layout: WindowsLayout,
        ours: bool,
        _alone: std::sync::MutexGuard<'static, ()>,
    }

    impl TestLayout {
        fn load(name: PCWSTR) -> Self {
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                GetKeyboardLayoutList, KLF_NOTELLSHELL, LoadKeyboardLayoutW,
            };
            static ALONE: Mutex<()> = Mutex::new(());
            let alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
            let mut before = [HKL::default(); 64];
            // SAFETY: a buffer of ours; loads without making it current.
            unsafe {
                let n = GetKeyboardLayoutList(Some(&mut before)) as usize;
                let layout = LoadKeyboardLayoutW(name, KLF_NOTELLSHELL).unwrap();
                TestLayout { ours: !before[..n].contains(&layout), layout: WindowsLayout(layout), _alone: alone }
            }
        }
    }

    impl Drop for TestLayout {
        fn drop(&mut self) {
            if self.ours {
                // SAFETY: the layout loaded above, which nobody else uses.
                unsafe {
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::UnloadKeyboardLayout(self.layout.0);
                }
            }
        }
    }

    /// "Água é ga" with every key as pressed, Shift itself included:
    /// `cargo test -p otherdesk-platform -- --ignored abnt`.
    #[test]
    #[ignore]
    fn abnt_accented_capitals_leave_later_typing_alone() {
        let layout = TestLayout::load(w!("00010416"));
        let slot = Mutex::new(Slot::default());
        let mut out = String::new();
        // Acute, Shift, A (with Shift), g, u, a, space, acute, e, space, g, a.
        for (scan, shift) in [
            (0x1A, false),
            (0x2A, false),
            (0x1E, true),
            (0x22, false),
            (0x16, false),
            (0x1E, false),
            (0x39, false),
            (0x1A, false),
            (0x12, false),
            (0x39, false),
            (0x22, false),
            (0x1E, false),
        ] {
            let mut held = Held::default();
            if shift {
                held.track(&InputEvent::Key { usage: usage::LEFT_SHIFT, pressed: true });
            }
            if let Typed::Text(t) = typed(&slot, &held, scan, false, &layout.layout) {
                out.push_str(&t);
            }
        }
        assert_eq!(out, "Água é ga");
    }

    /// Types on the Brazilian ABNT2 layout, loaded for the test and taken
    /// away after. Ignored by default, since it loads a layout:
    /// `cargo test -p otherdesk-platform -- --ignored abnt`.
    #[test]
    #[ignore]
    fn abnt_keys_type_what_is_printed_on_them() {
        let layout = TestLayout::load(w!("00010416"));
        let slot = Mutex::new(Slot::default());
        let mut held = Held::default();
        let mut typing = |scan: u32, keys: &[u32]| {
            held = Held::default();
            for &usage in keys {
                held.track(&InputEvent::Key { usage, pressed: true });
            }
            typed(&slot, &held, scan, false, &layout.layout)
        };
        let text = |s: &str| Typed::Text(s.into());
        let results = [
            (typing(0x27, &[]), text("ç")),
            (typing(0x27, &[usage::LEFT_SHIFT]), text("Ç")),
            (typing(0x73, &[]), text("/")),
            (typing(0x73, &[usage::RIGHT_SHIFT]), text("?")),
            // Acute, then a.
            (typing(0x1A, &[]), Typed::Dead),
            (typing(0x1E, &[]), text("á")),
            // Tilde, then A with Shift.
            (typing(0x28, &[]), Typed::Dead),
            (typing(0x1E, &[usage::LEFT_SHIFT]), text("Ã")),
            // Acute, then a key it doesn't go on.
            (typing(0x1A, &[]), Typed::Dead),
            (typing(0x30, &[]), text("´b")),
            // AltGr.
            (typing(0x10, &[usage::RIGHT_ALT]), text("/")),
            (typing(0x02, &[usage::RIGHT_ALT]), text("¹")),
            // Acute, then Enter, and then the number pad.
            (typing(0x1A, &[]), Typed::Dead),
            (typing(0x1C, &[]), Typed::Before("´".into())),
            (typing(0x1A, &[]), Typed::Dead),
            (typing(0x4C, &[]), Typed::Before("´".into())),
            // Two accents, then a letter.
            (typing(0x1A, &[]), Typed::Dead),
            (typing(0x28, &[]), text("´~")),
            (typing(0x1E, &[]), text("a")),
            // Keys that type nothing go as keys.
            (typing(0x1C, &[]), Typed::Nothing),
            (typing(0x3B, &[]), Typed::Nothing),
        ];
        for (i, (got, want)) in results.into_iter().enumerate() {
            assert_eq!(got, want, "step {i}");
        }
    }

    /// Types on the US-International layout, loaded for the test and taken
    /// away after: `cargo test -p otherdesk-platform -- --ignored international`.
    #[test]
    #[ignore]
    fn us_international_accents_type() {
        let layout = TestLayout::load(w!("00020409"));
        let slot = Mutex::new(Slot::default());
        let mut held = Held::default();
        let mut typing = |scan: u32, keys: &[u32]| {
            held = Held::default();
            for &usage in keys {
                held.track(&InputEvent::Key { usage, pressed: true });
            }
            typed(&slot, &held, scan, false, &layout.layout)
        };
        let text = |s: &str| Typed::Text(s.into());
        let results = [
            // Apostrophe, then a.
            (typing(0x28, &[]), Typed::Dead),
            (typing(0x1E, &[]), text("á")),
            // Apostrophe, then c.
            (typing(0x28, &[]), Typed::Dead),
            (typing(0x2E, &[]), text("ç")),
            // Apostrophe, then space: the apostrophe itself.
            (typing(0x28, &[]), Typed::Dead),
            (typing(0x39, &[]), text("'")),
            // Tilde (Shift+`), then a.
            (typing(0x29, &[usage::LEFT_SHIFT]), Typed::Dead),
            (typing(0x1E, &[]), text("ã")),
            // Circumflex (Shift+6), then e.
            (typing(0x07, &[usage::LEFT_SHIFT]), Typed::Dead),
            (typing(0x12, &[]), text("ê")),
            // Quote (Shift+'), then u.
            (typing(0x28, &[usage::LEFT_SHIFT]), Typed::Dead),
            (typing(0x16, &[]), text("ü")),
            // Apostrophe, then a key it doesn't go on.
            (typing(0x28, &[]), Typed::Dead),
            (typing(0x30, &[]), text("'b")),
            // AltGr.
            (typing(0x1E, &[usage::RIGHT_ALT]), text("á")),
            (typing(0x2E, &[usage::RIGHT_ALT]), text("©")),
        ];
        for (i, (got, want)) in results.into_iter().enumerate() {
            assert_eq!(got, want, "step {i}");
        }
    }
}
