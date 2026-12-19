//! Foreground-only mouse motion for games in a Windows viewer.
//! The normal window messages still carry buttons and the wheel.

#![allow(unsafe_code)]

use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::UI::Input::{
    GetRawInputData, GetRegisteredRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RAWMOUSE, RID_INPUT, RIDEV_DEVNOTIFY, RIDEV_REMOVE, RIM_TYPEMOUSE,
    RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ClipCursor, GetClipCursor, GetForegroundWindow, GetWindowRect, KillTimer, SetTimer,
};

use crate::input::InputEvent;

// Raw mouse registration belongs to the process. Two desktop viewers
// must never replace or remove one another's registration.
static OWNER: Mutex<()> = Mutex::new(());
const MOUSE: RAWINPUTDEVICE = RAWINPUTDEVICE {
    usUsagePage: 1,
    usUsage: 2,
    dwFlags: RAWINPUTDEVICE_FLAGS(0),
    hwndTarget: HWND(std::ptr::null_mut()),
};

const REMOVE: RAWINPUTDEVICE = RAWINPUTDEVICE { dwFlags: RIDEV_REMOVE, ..MOUSE };
const DEVICE_SIZE: u32 = size_of::<RAWINPUTDEVICE>() as u32;

/// Rune's event loop may already own the process's raw mouse. Preserve its
/// target and flags. REMOVE represents a process with no mouse registered.
fn current_mouse() -> Option<RAWINPUTDEVICE> {
    let mut devices = vec![RAWINPUTDEVICE::default(); 4];
    let mut count = devices.len() as u32;
    // SAFETY: the count is the capacity of the initialized array on each call.
    unsafe {
        let mut read = GetRegisteredRawInputDevices(Some(devices.as_mut_ptr()), &mut count, DEVICE_SIZE);
        if read == u32::MAX && count as usize > devices.len() {
            devices.resize(count as usize, RAWINPUTDEVICE::default());
            read = GetRegisteredRawInputDevices(Some(devices.as_mut_ptr()), &mut count, DEVICE_SIZE);
        }
        let registered = devices.get(..read as usize)?;
        Some(
            registered
                .iter()
                .find(|d| d.usUsagePage == MOUSE.usUsagePage && d.usUsage == MOUSE.usUsage)
                .copied()
                .unwrap_or(REMOVE),
        )
    }
}

struct Registration {
    _owner: MutexGuard<'static, ()>,
    hwnd: HWND,
    previous: RAWINPUTDEVICE,
}

impl Registration {
    fn take(hwnd: HWND) -> Option<Self> {
        let owner = OWNER.try_lock().ok()?;
        let mut previous = current_mouse()?;
        // The other raw mouse target in Otherdesk is Rune's winit event
        // loop. It requests device notifications, a flag Windows can omit
        // when enumerating registrations. Put it back on restore.
        if !previous.hwndTarget.is_invalid() {
            previous.dwFlags |= RIDEV_DEVNOTIFY;
        }
        // SAFETY: foreground messages to a window on this thread only.
        unsafe {
            RegisterRawInputDevices(&[RAWINPUTDEVICE { hwndTarget: hwnd, ..MOUSE }], DEVICE_SIZE).ok()?;
        }
        Some(Self { _owner: owner, hwnd, previous })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if current_mouse().is_some_and(|mouse| mouse.hwndTarget != self.hwnd) {
            return;
        }
        // SAFETY: restore the registration we replaced. Its window may
        // have closed in the meantime, in which case just unregister.
        unsafe {
            if RegisterRawInputDevices(&[self.previous], DEVICE_SIZE).is_err() {
                let _ = RegisterRawInputDevices(&[REMOVE], DEVICE_SIZE);
            }
        }
    }
}

pub(super) struct GameMouse {
    _registration: Registration,
    hwnd: HWND,
    timer: usize,
    clip: Option<RECT>,
}

impl GameMouse {
    pub fn start(hwnd: HWND, picture: HWND, timer: usize) -> Option<Self> {
        let mut rect = RECT::default();
        // SAFETY: both windows live on this thread. No background input or
        // suppression of ordinary mouse messages is requested.
        unsafe {
            GetWindowRect(picture, &mut rect).ok()?;
            if GetForegroundWindow() != hwnd || rect.right <= rect.left || rect.bottom <= rect.top {
                return None;
            }
            let mut mouse = Self { _registration: Registration::take(hwnd)?, hwnd, timer, clip: None };
            // A virtual desktop switch can happen without WM_ACTIVATE.
            if SetTimer(Some(hwnd), timer, 100, None) == 0 {
                return None;
            }
            let left = rect.left + (rect.right - rect.left) / 2;
            let top = rect.top + (rect.bottom - rect.top) / 2;
            let clip = RECT { left, top, right: left + 1, bottom: top + 1 };
            ClipCursor(Some(&clip)).ok()?;
            mouse.clip = Some(clip);
            mouse.active().then_some(mouse)
        }
    }

    fn owns_clip(&self) -> bool {
        let mut current = RECT::default();
        // SAFETY: plain query into a local RECT.
        unsafe { GetClipCursor(&mut current).is_ok() && Some(current) == self.clip }
    }

    pub fn active(&self) -> bool {
        // SAFETY: plain query.
        unsafe { GetForegroundWindow() == self.hwnd && self.owns_clip() }
    }

    pub fn motion(&self, data: LPARAM) -> Option<InputEvent> {
        let mut raw = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        // SAFETY: the handle is valid during WM_INPUT. Read at most one
        // fixed-size packet and check its type before accessing the union.
        unsafe {
            if GetForegroundWindow() != self.hwnd {
                return None;
            }
            let read = GetRawInputData(
                HRAWINPUT(data.0 as *mut _),
                RID_INPUT,
                Some((&raw mut raw).cast()),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            );
            if read != size_of::<RAWINPUT>() as u32 || raw.header.dwType != RIM_TYPEMOUSE.0 {
                return None;
            }
            relative(&raw.data.mouse)
        }
    }
}

impl Drop for GameMouse {
    fn drop(&mut self) {
        // SAFETY: still the process's sole raw mouse owner. Leave another
        // program's clip alone if the foreground already changed.
        unsafe {
            if self.owns_clip() {
                let _ = ClipCursor(None);
            }
            let _ = KillTimer(Some(self.hwnd), self.timer);
        }
    }
}

fn relative(mouse: &RAWMOUSE) -> Option<InputEvent> {
    let (dx, dy) = (mouse.lLastX, mouse.lLastY);
    (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0 && (dx != 0 || dy != 0)).then_some(InputEvent::MouseMove { dx, dy })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_restores_the_apps_mouse_registration() {
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE};
        use windows::core::w;

        // SAFETY: two message-only windows in the test process. Neither
        // takes focus, clips the cursor or requests background input.
        unsafe {
            let window = || {
                CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    None,
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let (app, viewer) = (window(), window());
            let original = current_mouse().unwrap();
            let app_device = RAWINPUTDEVICE { hwndTarget: app, dwFlags: RIDEV_DEVNOTIFY, ..MOUSE };
            RegisterRawInputDevices(&[app_device], DEVICE_SIZE).unwrap();
            let before = current_mouse().unwrap();
            assert_eq!(before.hwndTarget, app);
            let registration = Registration::take(viewer).unwrap();
            assert_eq!(registration.previous, app_device);
            assert_eq!(current_mouse().unwrap().hwndTarget, viewer);
            assert!(Registration::take(app).is_none());
            drop(registration);
            assert_eq!(current_mouse(), Some(before));
            RegisterRawInputDevices(&[original], DEVICE_SIZE).unwrap();
            drop(Registration::take(viewer).unwrap());
            assert_eq!(current_mouse(), Some(original));
            DestroyWindow(viewer).unwrap();
            DestroyWindow(app).unwrap();
        }
    }

    #[test]
    fn only_relative_motion_reaches_the_game() {
        let mut mouse = RAWMOUSE::default();
        assert_eq!(relative(&mouse), None);
        mouse.lLastX = -31;
        mouse.lLastY = 9;
        assert_eq!(relative(&mouse), Some(InputEvent::MouseMove { dx: -31, dy: 9 }));
        mouse.usFlags = MOUSE_MOVE_ABSOLUTE;
        assert_eq!(relative(&mouse), None);
    }
}
