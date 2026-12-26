//! Moving the windows on this computer's other monitors to the one a
//! watcher sees, such as a virtual display that starts empty.

#![allow(unsafe_code)]

use std::ffi::c_void;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    MonitorFromRect, MonitorFromWindow,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetSystemMetrics, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect,
    IsIconic, IsWindowVisible, IsZoomed, SM_CMONITORS, SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos, ShowWindowAsync,
    WINDOWPLACEMENT, WPF_ASYNCWINDOWPLACEMENT, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use super::session;
use crate::{PlatformError, Result};

/// The desktop and the taskbars, which belong to their monitor.
const SHELL: [&str; 4] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"];

pub(crate) fn several_monitors() -> bool {
    // SAFETY: a plain query.
    unsafe { GetSystemMetrics(SM_CMONITORS) > 1 }
}

/// Moves every window that is on another monitor, minimized ones too, to
/// the monitor with the corner `corner`. A window that Windows won't let
/// this program move stays.
pub(crate) fn bring_to(corner: (i32, i32)) -> Result<()> {
    if !session::on_persons_desktop() {
        return Err(PlatformError::Os("there are no windows to move while this computer is locked".into()));
    }
    // SAFETY: plain calls; the thread's DPI awareness is put back after.
    unsafe {
        let was = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let to = MonitorFromPoint(POINT { x: corner.0, y: corner.1 }, MONITOR_DEFAULTTOPRIMARY);
        // Lowest first, so those that come forward as they move end up in
        // the order they were in.
        for window in windows().into_iter().rev().filter(|w| movable(*w)) {
            bring(window, to);
        }
        if !was.is_invalid() {
            SetThreadDpiAwarenessContext(was);
        }
    }
    Ok(())
}

/// Every window of this desktop, the front one first.
fn windows() -> Vec<HWND> {
    unsafe extern "system" fn add(window: HWND, all: LPARAM) -> BOOL {
        // SAFETY: the list below, which outlives the enumeration.
        unsafe { (*(all.0 as *mut Vec<HWND>)).push(window) };
        true.into()
    }
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: `add` runs only during this call.
    let _ = unsafe { EnumWindows(Some(add), LPARAM(&raw mut all as isize)) };
    all
}

/// Whether it is a window a person sees and could move.
fn movable(window: HWND) -> bool {
    // SAFETY: queries on a window that may be gone by now, which fail then;
    // each buffer goes with its size.
    unsafe {
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
        if !IsWindowVisible(window).as_bool() || style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) != 0 {
            return false;
        }
        // Windows of other virtual desktops, and of suspended apps.
        let mut cloaked = 0u32;
        let _ =
            DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast::<c_void>(), size_of::<u32>() as u32);
        let mut class = [0u16; 64];
        let len = GetClassNameW(window, &mut class).max(0) as usize;
        cloaked == 0 && !SHELL.contains(&String::from_utf16_lossy(&class[..len]).as_str())
    }
}

/// A monitor's whole area, and the part the taskbar leaves free.
fn areas(monitor: HMONITOR) -> Option<(RECT, RECT)> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: a struct with its size.
    unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool().then_some((info.rcMonitor, info.rcWork))
}

/// Moves `window` to the monitor `to`, unless it is there.
fn bring(window: HWND, to: HMONITOR) {
    let Some(placed) = placement(window) else { return };
    // SAFETY: plain queries.
    let from = unsafe {
        // A minimized window is nowhere: it counts where it comes back.
        if IsIconic(window).as_bool() {
            MonitorFromRect(&placed.rcNormalPosition, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST)
        }
    };
    if from != to
        && let (Some(from), Some(to)) = (areas(from), areas(to))
    {
        put(window, placed, from, to);
    }
}

fn placement(window: HWND) -> Option<WINDOWPLACEMENT> {
    let mut placed = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // SAFETY: a struct with its size; it fails if the window is gone.
    unsafe { GetWindowPlacement(window, &mut placed) }.ok().map(|()| placed)
}

/// Moves `window`, `placed` so, from a monitor with the [`areas`] `from`
/// to one with `to`. Never waits for the window's program, which may not
/// be answering.
fn put(window: HWND, mut placed: WINDOWPLACEMENT, (whole, free): (RECT, RECT), (to_whole, to_free): (RECT, RECT)) {
    // SAFETY: structs with their sizes; the window may be gone, and then
    // each call fails.
    unsafe {
        let (minimized, maximized) = (IsIconic(window).as_bool(), IsZoomed(window).as_bool());
        if minimized || maximized {
            placed.rcNormalPosition = moved(placed.rcNormalPosition, free, to_free);
            placed.flags |= WPF_ASYNCWINDOWPLACEMENT;
            // A maximized window stays on its monitor unless it is restored
            // on the way.
            placed.showCmd = if minimized { SW_SHOWMINNOACTIVE } else { SW_SHOWNOACTIVATE }.0 as u32;
            if SetWindowPlacement(window, &placed).is_ok() && maximized {
                let _ = ShowWindowAsync(window, SW_SHOWMAXIMIZED);
            }
            return;
        }
        let mut now = RECT::default();
        if GetWindowRect(window, &mut now).is_err() {
            return;
        }
        // One that fills its monitor goes on to fill the other.
        let place = if now == whole { to_whole } else { moved(now, free, to_free) };
        let _ = SetWindowPos(
            window,
            None,
            place.left,
            place.top,
            place.right - place.left,
            place.bottom - place.top,
            SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
}

/// Where a window at `window` on a monitor whose free area is `from` goes
/// on one whose free area is `to`: as big as it was if it fits, with the
/// room around it shared as it was, and whole.
fn moved(window: RECT, from: RECT, to: RECT) -> RECT {
    let along = |start: i32, end: i32, (from, from_end): (i32, i32), (to, to_end): (i32, i32)| {
        let size = (end - start).clamp(0, to_end - to);
        let room = f64::from((from_end - from) - (end - start));
        let share = if room > 0.0 { (f64::from(start - from) / room).clamp(0.0, 1.0) } else { 0.0 };
        let at = to + (share * f64::from(to_end - to - size)).round() as i32;
        (at, at + size)
    };
    let (left, right) = along(window.left, window.right, (from.left, from.right), (to.left, to.right));
    let (top, bottom) = along(window.top, window.bottom, (from.top, from.bottom), (to.top, to.bottom));
    RECT { left, top, right, bottom }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
        RECT { left, top, right: left + width, bottom: top + height }
    }

    #[test]
    fn a_window_lands_whole_and_where_it_was_on_the_other_monitor() {
        let (from, to) = (rect(-1920, 200, 1920, 1040), rect(0, 0, 2880, 1752));
        // In the corners and in the middle.
        assert_eq!(moved(rect(-1920, 200, 800, 600), from, to), rect(0, 0, 800, 600));
        assert_eq!(moved(rect(-800, 640, 800, 600), from, to), rect(2080, 1152, 800, 600));
        assert_eq!(moved(rect(-1360, 420, 800, 600), from, to), rect(1040, 576, 800, 600));
        // Partly outside its monitor, and too big for the other.
        assert_eq!(moved(rect(-2100, 100, 800, 600), from, to), rect(0, 0, 800, 600));
        assert_eq!(moved(rect(100, 50, 2700, 1700), to, from), rect(-1920, 200, 1920, 1040));
    }

    #[test]
    fn the_shell_never_moves() {
        for window in windows() {
            let mut class = [0u16; 64];
            // SAFETY: a buffer with its size.
            let len = unsafe { GetClassNameW(window, &mut class) }.max(0) as usize;
            if SHELL.contains(&String::from_utf16_lossy(&class[..len]).as_str()) {
                assert!(!movable(window));
            }
        }
    }

    /// Shows a window for a moment. Ignored by default: `cargo test -p
    /// otherdesk-platform -- --ignored minimized_and_maximized`.
    #[test]
    #[ignore]
    fn windows_move_and_stay_minimized_and_maximized() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_RESTORE, ShowWindow,
            WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        use windows::core::w;
        let pump = || {
            for _ in 0..30 {
                let mut msg = MSG::default();
                // SAFETY: this thread's messages.
                unsafe {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        // Two halves of the screen stand in for two monitors.
        let (a, b) = (rect(0, 0, 700, 700), rect(700, 0, 700, 700));
        // SAFETY: a window of this test, which ends with it.
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("moved"),
                style,
                100,
                100,
                400,
                300,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            pump();
            assert!(movable(window) && windows().contains(&window));
            let there = moved(rect(100, 100, 400, 300), a, b);
            for how in [SW_RESTORE, SW_SHOWMINNOACTIVE, SW_SHOWMAXIMIZED] {
                let _ = ShowWindow(window, SW_RESTORE);
                SetWindowPos(window, None, 100, 100, 400, 300, SWP_NOZORDER).unwrap();
                let _ = ShowWindow(window, how);
                pump();
                put(window, placement(window).unwrap(), (a, a), (b, b));
                pump();
                assert_eq!(IsIconic(window).as_bool(), how == SW_SHOWMINNOACTIVE);
                assert_eq!(IsZoomed(window).as_bool(), how == SW_SHOWMAXIMIZED);
                let _ = ShowWindow(window, SW_RESTORE);
                pump();
                let mut now = RECT::default();
                GetWindowRect(window, &mut now).unwrap();
                assert_eq!(now, there, "{how:?}");
            }
            let _ = DestroyWindow(window);
        }
    }
}
