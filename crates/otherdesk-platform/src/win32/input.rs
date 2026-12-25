//! Replaying another computer's mouse and keyboard with `SendInput`, as
//! scancodes so this computer's own keyboard layout applies.
//!
//! Windows won't let it reach windows of programs running as
//! administrator unless Otherdesk runs elevated too, nor the lock and
//! sign-in screens and UAC prompts unless it runs as SYSTEM: the screen
//! host the Otherdesk service starts does, and follows Windows onto them.

#![allow(unsafe_code)]

use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNORMAL,
};
use windows::core::w;

use super::keymap::scancode_of;
use super::{session, window_mover};
use crate::input::{Held, InputEvent, InputInjector, MouseButton, Shortcut};
use crate::screen::ScreenArea;
use crate::{PlatformError, Result};

/// Marks input Otherdesk makes itself, so its own keyboard hook can tell
/// it apart from keys people press (some keyboards' software sends those
/// as made-up input too).
pub(crate) const MARK: usize = 0x07E5_DE5C;

#[derive(Default)]
pub(crate) struct SendInputInjector {
    held: Held,
    /// The monitor pointer moves are across, in real pixels; `None` for
    /// the main monitor.
    area: Option<ScreenArea>,
}

/// Releases Windows refused, with a UAC prompt or the lock screen in front
/// that this program may not reach. The keys stay down on this computer
/// until they get through, so this outlives the injector that made them.
static OWED: Mutex<Owed> = Mutex::new(Owed { releases: Vec::new(), retrying: false });

/// How often releases Windows refused are tried again with no other input.
const RETRY_EVERY: Duration = Duration::from_millis(500);

struct Owed {
    releases: Vec<InputEvent>,
    /// A thread is trying them again.
    retrying: bool,
}

impl Owed {
    /// Tries the releases again, in order, until one is refused.
    fn pay(&mut self, send: &mut dyn FnMut(&InputEvent) -> Result<()>) {
        while let Some(first) = self.releases.first() {
            if send(first).is_err() {
                return;
            }
            self.releases.remove(0);
        }
    }

    /// Sends `event` after what is owed, and keeps `held` and what is owed
    /// true to what Windows took.
    fn deliver(
        &mut self,
        held: &mut Held,
        event: &InputEvent,
        send: &mut dyn FnMut(&InputEvent) -> Result<()>,
    ) -> Result<()> {
        self.pay(send);
        let (press, release) = match event {
            InputEvent::Key { pressed, .. } | InputEvent::MouseButton { pressed, .. } => (*pressed, !*pressed),
            _ => (false, false),
        };
        // Of something not held, better left out.
        if release && !held.holds(event) {
            return Ok(());
        }
        let sent = send(event);
        if release {
            held.track(event);
            if sent.is_err() {
                self.releases.push(event.clone());
            }
        } else if press && sent.is_ok() {
            held.track(event);
            // Down again because someone presses it now.
            self.releases.retain(|r| !Held::same(r, event));
        }
        sent
    }

    /// Whether to start a thread that tries what is owed again.
    fn needs_retry(&mut self) -> bool {
        !self.releases.is_empty() && !std::mem::replace(&mut self.retrying, true)
    }
}

fn owed() -> std::sync::MutexGuard<'static, Owed> {
    OWED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Tries what is owed again on a thread of its own, until all of it got
/// through: no other input may come.
fn retry(owed: &mut Owed) {
    if !owed.needs_retry() {
        return;
    }
    let started = std::thread::Builder::new().name("otherdesk-release".into()).spawn(|| {
        loop {
            std::thread::sleep(RETRY_EVERY);
            session::follow_input_desktop();
            let mut owed = self::owed();
            owed.pay(&mut |event| send(&inputs(event)?));
            if owed.releases.is_empty() {
                owed.retrying = false;
                return;
            }
        }
    });
    // Without it, the next event tries again.
    owed.retrying = started.is_ok();
}

impl InputInjector for SendInputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        if let &InputEvent::Shortcut(shortcut) = event {
            if shortcut == Shortcut::BringWindows {
                session::follow_input_desktop();
                return window_mover::bring_to(self.area.map_or((0, 0), |a| (a.x, a.y)));
            }
            return do_shortcut(shortcut);
        }
        // Input goes to the desktop this thread is on: keep up with the
        // lock screen and UAC prompts coming and going.
        session::follow_input_desktop_every(Duration::from_millis(250));
        let area = self.area;
        let mut owed = owed();
        let sent = owed.deliver(&mut self.held, event, &mut |event| {
            let inputs = match (event, area) {
                // The other monitors may have moved since: ask every time.
                (&InputEvent::MouseTo { x, y }, Some(area)) => vec![across(area, desktop(), x, y)],
                _ => inputs(event)?,
            };
            let mut sent = send(&inputs);
            if sent.is_err() && session::follow_input_desktop() {
                sent = send(&inputs);
            }
            sent
        });
        retry(&mut owed);
        drop(owed);
        match (event, &sent) {
            (InputEvent::Key { usage, pressed }, _) => {
                super::virtual_files::trace_line(format!("injected key {usage:#x} pressed {pressed}: {sent:?}"));
            }
            // What is typed may be a password.
            (InputEvent::Text(_), Err(e)) => super::virtual_files::trace_line(format!("injecting text: {e}")),
            (_, Err(e)) => super::virtual_files::trace_line(format!("injecting {event:?}: {e}")),
            _ => {}
        }
        sent
    }

    fn set_area(&mut self, area: Option<ScreenArea>) {
        self.area = area.filter(|a| (a.x, a.y) != (0, 0));
    }

    fn shortcuts(&self) -> Vec<Shortcut> {
        let mut offered = Vec::new();
        if session::can_press_ctrl_alt_del() {
            offered.push(Shortcut::CtrlAltDel);
        }
        // Task Manager runs as administrator: input from a program that
        // doesn't can't reach it.
        if session::is_system() || session::is_elevated() {
            offered.push(Shortcut::TaskManager);
        }
        offered.push(Shortcut::Lock);
        if window_mover::several_monitors() {
            offered.push(Shortcut::BringWindows);
        }
        offered
    }
}

/// The whole desktop, all monitors, in real pixels.
fn desktop() -> ScreenArea {
    // SAFETY: plain calls; the thread's DPI awareness is put back after.
    unsafe {
        let was = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let desk = ScreenArea {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
        };
        if !was.is_invalid() {
            SetThreadDpiAwarenessContext(was);
        }
        desk
    }
}

/// A move to `x`, `y` (0 to 65535 across `area`) as an absolute move on
/// the whole desktop `desk`, where 0 to 65535 spans every monitor.
fn across(area: ScreenArea, desk: ScreenArea, x: u16, y: u16) -> INPUT {
    let to = |at: u16, start: i32, len: u32, dstart: i32, dlen: u32| {
        let px = i64::from(start) + i64::from(at) * i64::from(len) / 65536;
        let d = i64::from(dlen);
        (((px - i64::from(dstart)) * 65536 + d - 1) / d).clamp(0, 65535) as i32
    };
    mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        to(x, area.x, area.width, desk.x, desk.width),
        to(y, area.y, area.height, desk.y, desk.height),
        0,
    )
}

impl Drop for SendInputInjector {
    fn drop(&mut self) {
        session::follow_input_desktop();
        let mut owed = owed();
        for event in self.held.clone().release_all() {
            let _ = owed.deliver(&mut self.held, &event, &mut |event| send(&inputs(event)?));
        }
        retry(&mut owed);
    }
}

/// Does what a shortcut Windows keeps to itself does: pressed by a
/// program, Windows ignores it.
fn do_shortcut(shortcut: Shortcut) -> Result<()> {
    super::virtual_files::trace_line(format!("shortcut {shortcut:?}"));
    let lock = || {
        // SAFETY: a plain call; it locks this session.
        unsafe { LockWorkStation() }.map_err(|e| PlatformError::Os(format!("Windows didn't lock: {}", e.message())))
    };
    match shortcut {
        Shortcut::CtrlAltDel => session::press_ctrl_alt_del(),
        // Needs to know the monitor: `inject` does it.
        Shortcut::BringWindows => Ok(()),
        // SYSTEM has no session of its own to lock: the person signed in
        // locks theirs.
        Shortcut::Lock if session::is_system() => {
            session::run_as_user("rundll32.exe user32.dll,LockWorkStation", false).or_else(|_| lock())
        }
        Shortcut::Lock => lock(),
        // For the person signed in, not as SYSTEM.
        Shortcut::TaskManager if session::is_system() => session::run_as_user("taskmgr.exe", true),
        Shortcut::TaskManager => {
            // Through the shell, which asks Windows to raise it when it
            // must, and brings it forward if it is open already.
            // SAFETY: constant, zero-terminated strings.
            let done = unsafe { ShellExecuteW(None, w!("open"), w!("taskmgr.exe"), None, None, SW_SHOWNORMAL) };
            // Above 32 means it started.
            if done.0 as usize > 32 {
                Ok(())
            } else {
                Err(PlatformError::Os(format!("Task Manager didn't open ({})", done.0 as usize)))
            }
        }
    }
}

fn inputs(event: &InputEvent) -> Result<Vec<INPUT>> {
    Ok(match event {
        InputEvent::Shortcut(_) => Vec::new(),
        // Each UTF-16 unit pressed and let go as a character of its own,
        // whatever this computer's keyboard layout.
        InputEvent::Text(text) => text
            .encode_utf16()
            .flat_map(|unit| [key(unit, KEYEVENTF_UNICODE), key(unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)])
            .collect(),
        event => vec![to_input(event)?],
    })
}

fn to_input(event: &InputEvent) -> Result<INPUT> {
    Ok(match *event {
        InputEvent::Text(_) | InputEvent::Shortcut(_) => unreachable!("handled in `inputs`"),
        // The main screen spans 0 to 65535 both ways in absolute moves,
        // whatever its resolution and scaling.
        InputEvent::MouseTo { x, y } => mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, i32::from(x), i32::from(y), 0),
        InputEvent::MouseMove { dx, dy } => mouse(MOUSEEVENTF_MOVE, dx, dy, 0),
        InputEvent::MouseButton { button, pressed } => {
            let (down, up, data) = match button {
                MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                MouseButton::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                MouseButton::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
            };
            mouse(if pressed { down } else { up }, 0, 0, data)
        }
        InputEvent::Wheel { dx: 0, dy } => mouse(MOUSEEVENTF_WHEEL, 0, 0, dy),
        InputEvent::Wheel { dx, .. } => mouse(MOUSEEVENTF_HWHEEL, 0, 0, dx),
        InputEvent::Key { usage, pressed } => {
            let scancode =
                scancode_of(usage).ok_or_else(|| PlatformError::Os(format!("no key for usage {usage:#x}")))?;
            let mut flags = KEYEVENTF_SCANCODE;
            if scancode & 0xE000 == 0xE000 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            key(scancode & 0xFF, flags)
        }
    })
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, dwExtraInfo: MARK, ..Default::default() },
        },
    }
}

fn key(scancode: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wScan: scancode, dwFlags: flags, dwExtraInfo: MARK, ..Default::default() },
        },
    }
}

pub(crate) fn send(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: a slice of fully built INPUTs and its element size.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err(PlatformError::Os(format!("Windows refused the input: {}", windows::core::Error::from_thread().message())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SM_CXSCREEN, SM_CYSCREEN, SetCursorPos};

    #[test]
    fn game_controls_use_relative_motion_and_hardware_key_codes() {
        let motion = to_input(&InputEvent::MouseMove { dx: -123, dy: 36 }).unwrap();
        assert_eq!(motion.r#type, INPUT_MOUSE);
        // SAFETY: checked the INPUT union's tag above. No real input is sent.
        let mi = unsafe { motion.Anonymous.mi };
        assert_eq!((mi.dx, mi.dy, mi.dwFlags), (-123, 36, MOUSEEVENTF_MOVE));
        for pressed in [true, false] {
            let w = to_input(&InputEvent::Key { usage: 0x1A, pressed }).unwrap();
            assert_eq!(w.r#type, INPUT_KEYBOARD);
            // SAFETY: checked the INPUT union's tag above.
            let ki = unsafe { w.Anonymous.ki };
            assert_eq!(ki.wScan, 0x11);
            assert_eq!(ki.dwFlags, if pressed { KEYEVENTF_SCANCODE } else { KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP });
        }
    }

    /// Moves this computer's pointer, then puts it back. Ignored by
    /// default: `cargo test -p otherdesk-platform -- --ignored pointer`.
    #[test]
    #[ignore]
    fn the_pointer_goes_where_it_is_sent() {
        // SAFETY: plain Win32 calls with valid out-pointers.
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let mut was = POINT::default();
            GetCursorPos(&mut was).unwrap();
            let mut injector = SendInputInjector::default();
            injector.inject(&InputEvent::MouseTo { x: 32768, y: 16384 }).unwrap();
            let mut now = POINT::default();
            GetCursorPos(&mut now).unwrap();
            let _ = SetCursorPos(was.x, was.y);
            let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            assert!((now.x - w / 2).abs() <= 2 && (now.y - h / 4).abs() <= 2, "{now:?} on {w}x{h}");
        }
    }

    /// Replays A as the watcher would and checks a window of ours in front
    /// gets it. Ignored by default, since it takes the front:
    /// `cargo test -p otherdesk-platform -- --ignored keys_sent`.
    #[test]
    #[ignore]
    fn keys_sent_reach_the_window_in_front() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow, MSG, PM_REMOVE,
            PeekMessageW, RegisterClassW, SW_SHOW, SetForegroundWindow, ShowWindow, TranslateMessage, WM_CHAR,
            WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        use windows::core::w;
        static CHAR: AtomicU32 = AtomicU32::new(0);
        extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            if msg == WM_CHAR {
                CHAR.store(wparam.0 as u32, Ordering::SeqCst);
            }
            // SAFETY: default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        // SAFETY: a window of our own on this thread, pumped below.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: instance.into(),
                lpszClassName: w!("OtherdeskKeyTarget"),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                Default::default(),
                w!("OtherdeskKeyTarget"),
                w!("Otherdesk key target"),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                300,
                200,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let pump = |ms: u64| {
                let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
                while std::time::Instant::now() < until {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            };
            pump(300);
            assert_eq!(GetForegroundWindow(), hwnd, "Windows didn't let the test window come to the front");
            let mut injector = SendInputInjector::default();
            injector.inject(&InputEvent::Key { usage: 0x04, pressed: true }).unwrap();
            injector.inject(&InputEvent::Key { usage: 0x04, pressed: false }).unwrap();
            pump(300);
            let _ = DestroyWindow(hwnd);
        }
        assert_eq!(CHAR.load(Ordering::SeqCst), u32::from('a'));
    }

    fn shift(pressed: bool) -> InputEvent {
        InputEvent::Key { usage: 0xE1, pressed }
    }

    fn click(pressed: bool) -> InputEvent {
        InputEvent::MouseButton { button: MouseButton::Left, pressed }
    }

    /// A Windows that takes input or refuses it, as told.
    #[derive(Default)]
    struct Taking {
        refuses: bool,
        took: Vec<InputEvent>,
    }

    impl Taking {
        fn send(&mut self, event: &InputEvent) -> Result<()> {
            if self.refuses {
                return Err(PlatformError::Os("refused".into()));
            }
            self.took.push(event.clone());
            Ok(())
        }
    }

    #[test]
    fn a_refused_release_goes_before_the_next_event() {
        let (mut owed, mut held) = (Owed { releases: Vec::new(), retrying: false }, Held::default());
        let mut windows = Taking::default();
        let mut deliver = |windows: &mut Taking, owed: &mut Owed, event: &InputEvent| {
            owed.deliver(&mut held, event, &mut |e| windows.send(e)).is_ok()
        };
        assert!(deliver(&mut windows, &mut owed, &shift(true)));
        assert!(deliver(&mut windows, &mut owed, &click(true)));
        assert!(!owed.needs_retry());
        windows.refuses = true;
        assert!(!deliver(&mut windows, &mut owed, &click(false)));
        assert!(!deliver(&mut windows, &mut owed, &shift(false)));
        assert!(owed.needs_retry());
        assert!(!owed.needs_retry(), "one thread is enough");
        // Still refused: nothing is lost, nor owed twice.
        assert!(!deliver(&mut windows, &mut owed, &InputEvent::MouseTo { x: 1, y: 1 }));
        assert!(deliver(&mut windows, &mut owed, &shift(false)));
        assert_eq!(owed.releases, [click(false), shift(false)]);
        windows.refuses = false;
        windows.took.clear();
        assert!(deliver(&mut windows, &mut owed, &InputEvent::MouseTo { x: 2, y: 2 }));
        assert_eq!(windows.took, [click(false), shift(false), InputEvent::MouseTo { x: 2, y: 2 }]);
        assert!(owed.releases.is_empty());
    }

    #[test]
    fn a_refused_release_goes_with_no_other_event() {
        let (mut owed, mut held) = (Owed { releases: Vec::new(), retrying: false }, Held::default());
        let mut windows = Taking::default();
        owed.deliver(&mut held, &shift(true), &mut |e| windows.send(e)).unwrap();
        windows.refuses = true;
        assert!(owed.deliver(&mut held, &shift(false), &mut |e| windows.send(e)).is_err());
        owed.pay(&mut |e| windows.send(e));
        assert_eq!(owed.releases, [shift(false)]);
        windows.refuses = false;
        owed.pay(&mut |e| windows.send(e));
        assert_eq!(windows.took, [shift(true), shift(false)]);
        assert!(owed.releases.is_empty() && held.is_empty());
    }

    #[test]
    fn a_refused_press_is_not_held_and_a_new_one_is_not_let_go_of() {
        let (mut owed, mut held) = (Owed { releases: Vec::new(), retrying: false }, Held::default());
        let mut refuses = |_: &InputEvent| Err(PlatformError::Os("refused".into()));
        assert!(owed.deliver(&mut held, &shift(true), &mut refuses).is_err());
        assert!(held.is_empty());
        // Its release has nothing to let go of.
        owed.deliver(&mut held, &shift(false), &mut refuses).unwrap();
        assert!(owed.releases.is_empty());
        // Owed, and pressed again: the release goes first, never after.
        owed.releases.push(shift(false));
        let mut windows = Taking::default();
        owed.deliver(&mut held, &shift(true), &mut |e| windows.send(e)).unwrap();
        assert_eq!(windows.took, [shift(false), shift(true)]);
        assert!(owed.releases.is_empty() && held.has_key(0xE1));
        // Even if only the press got through.
        owed.releases.push(shift(false));
        let mut calls = 0;
        let mut second = |_: &InputEvent| {
            calls += 1;
            if calls == 1 { Err(PlatformError::Os("refused".into())) } else { Ok(()) }
        };
        owed.deliver(&mut held, &shift(true), &mut second).unwrap();
        assert!(owed.releases.is_empty() && held.has_key(0xE1));
    }

    #[test]
    fn moves_on_another_monitor_land_on_it() {
        // A 1920x1080 main monitor with a 2560x1440 one to its left.
        let desk = ScreenArea { x: -2560, y: 0, width: 4480, height: 1440 };
        let left = ScreenArea { x: -2560, y: 0, width: 2560, height: 1440 };
        let at = |x, y| {
            // SAFETY: reading the mouse member of a mouse INPUT.
            let mi = unsafe { across(left, desk, x, y).Anonymous.mi };
            // Where Windows puts it: the inverse of the mapping.
            (desk.x + (mi.dx as i64 * 4480 / 65536) as i32, (mi.dy as i64 * 1440 / 65536) as i32)
        };
        assert_eq!(at(0, 0), (-2560, 0));
        assert_eq!(at(32768, 32768), (-1280, 720));
        assert_eq!(at(65535, 65535), (-1, 1439));
    }
}
