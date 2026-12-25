//! Where Otherdesk runs and with what rights, and starting programs for
//! the person signed in.
//!
//! The screen host a Windows service starts runs as SYSTEM on the
//! computer's own screen: it follows Windows onto the lock and sign-in
//! screens and UAC prompts (each a desktop of its own), and starts Task
//! Manager and the like as the person signed in rather than as itself.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, IsWellKnownSid, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE, TOKEN_LINKED_TOKEN, TOKEN_QUERY,
    TOKEN_USER, TokenElevation, TokenElevationType, TokenElevationTypeLimited, TokenLinkedToken, TokenUser,
    WinLocalSystemSid,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, EVENT_MODIFY_STATE, GetCurrentProcess, GetCurrentProcessId,
    GetCurrentThreadId, OpenEventW, OpenProcessToken, PROCESS_INFORMATION, STARTUPINFOW, SetEvent,
};
use windows::core::{PCWSTR, PWSTR, w};

use crate::{PlatformError, Result};

/// The event the Otherdesk service waits on to press Ctrl+Alt+Del: only a
/// service may, so the screen host asks it to.
pub(crate) const SAS_EVENT: PCWSTR = w!("Global\\OtherdeskSAS");

/// Everything a desktop allows.
const DESKTOP_ALL: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x1000_0000);

/// The desktop this thread was moved to (closed when it moves again), its
/// name, and when it last looked.
#[derive(Default)]
struct Following {
    handle: Option<HDESK>,
    name: Option<String>,
    looked: Option<Instant>,
}

thread_local! {
    static FOLLOWING: RefCell<Following> = RefCell::default();
}

/// Moves this thread to the desktop that takes input now: the normal one,
/// or the one of the lock and sign-in screens and UAC prompts. Only
/// SYSTEM may enter that one; anyone else stays where it is. True when it
/// moved.
pub(crate) fn follow_input_desktop() -> bool {
    // SAFETY: handles opened here are closed here, except the one the
    // thread is on, which is kept until it moves again.
    unsafe {
        let Ok(input) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ALL) else {
            return false;
        };
        let name = desktop_name(input);
        FOLLOWING.with(|f| {
            let mut f = f.borrow_mut();
            f.looked = Some(Instant::now());
            if f.name.is_none() {
                // Where the thread started.
                f.name = GetThreadDesktop(GetCurrentThreadId()).ok().and_then(desktop_name);
            }
            if name.is_some() && f.name == name {
                let _ = CloseDesktop(input);
                return false;
            }
            if SetThreadDesktop(input).is_err() {
                let _ = CloseDesktop(input);
                return false;
            }
            if let Some(old) = f.handle.replace(input) {
                let _ = CloseDesktop(old);
            }
            f.name = name;
            true
        })
    }
}

/// [`follow_input_desktop`], at most once every `every`.
pub(crate) fn follow_input_desktop_every(every: Duration) -> bool {
    let due = FOLLOWING.with(|f| f.borrow().looked.is_none_or(|t| t.elapsed() >= every));
    due && follow_input_desktop()
}

/// Whether this thread is on the desktop with the person's windows, not
/// that of the lock and sign-in screens or a UAC prompt.
pub(crate) fn on_persons_desktop() -> bool {
    // SAFETY: a handle Windows keeps for this thread.
    let name = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok().and_then(desktop_name);
    name.is_some_and(|n| n.eq_ignore_ascii_case("default"))
}

fn desktop_name(desk: HDESK) -> Option<String> {
    let mut name = [0u16; 128];
    let mut needed = 0;
    // SAFETY: the buffer and its size in bytes.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            (name.len() * 2) as u32,
            Some(&mut needed),
        )
        .ok()?;
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..len]))
}

/// Closes a handle when dropped.
pub(crate) struct Owned(pub(crate) HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: a handle this owns.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn own_token() -> Option<Owned> {
    let mut token = HANDLE::default();
    // SAFETY: the process's own token, closed when dropped.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    Some(Owned(token))
}

/// One fixed-size piece of information about `token`.
fn token_info<T: Default>(token: HANDLE, class: windows::Win32::Security::TOKEN_INFORMATION_CLASS) -> Option<T> {
    let mut info = T::default();
    let mut len = 0;
    // SAFETY: room for one `T`, the size Windows writes for these classes.
    unsafe {
        GetTokenInformation(token, class, Some((&raw mut info).cast()), std::mem::size_of::<T>() as u32, &mut len)
    }
    .ok()?;
    Some(info)
}

/// Whether this program runs as SYSTEM, as the screen host does.
pub(crate) fn is_system() -> bool {
    static SYSTEM: OnceLock<bool> = OnceLock::new();
    *SYSTEM.get_or_init(|| {
        let Some(token) = own_token() else { return false };
        // TOKEN_USER points into the bytes after it.
        let mut buf = [0u64; 32];
        let mut len = 0;
        // SAFETY: a buffer big enough for a user and its SID, aligned for
        // the pointer in it.
        unsafe {
            if GetTokenInformation(token.0, TokenUser, Some(buf.as_mut_ptr().cast()), 256, &mut len).is_err() {
                return false;
            }
            let user = &*buf.as_ptr().cast::<TOKEN_USER>();
            IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool()
        }
    })
}

/// Whether this program runs as administrator (elevated).
pub(crate) fn is_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| {
        own_token()
            .and_then(|t| token_info::<TOKEN_ELEVATION>(t.0, TokenElevation))
            .is_some_and(|e| e.TokenIsElevated != 0)
    })
}

/// Whether the Otherdesk service is there to press Ctrl+Alt+Del.
pub(crate) fn can_press_ctrl_alt_del() -> bool {
    // SAFETY: a constant name; the handle is closed when dropped.
    unsafe { OpenEventW(EVENT_MODIFY_STATE, false, SAS_EVENT) }.map(Owned).is_ok()
}

/// Asks the Otherdesk service to press Ctrl+Alt+Del.
pub(crate) fn press_ctrl_alt_del() -> Result<()> {
    let fail = |e: windows::core::Error| {
        PlatformError::Os(format!("Ctrl+Alt+Del needs the Otherdesk service: {}", e.message()))
    };
    // SAFETY: as above.
    unsafe {
        let event = Owned(OpenEventW(EVENT_MODIFY_STATE, false, SAS_EVENT).map_err(fail)?);
        SetEvent(event.0).map_err(fail)
    }
}

/// Starts `command` as the person signed in to this program's session (as
/// administrator, if they are one and `elevated`), on their desktop. Needs
/// SYSTEM; fails when nobody is signed in.
pub(crate) fn run_as_user(command: &str, elevated: bool) -> Result<()> {
    let fail = |what: &str, e: windows::core::Error| PlatformError::Os(format!("{what}: {}", e.message()));
    // SAFETY: every handle and block made here is released here; the
    // strings are zero-terminated and outlive the calls.
    unsafe {
        let mut session = 0;
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session).map_err(|e| fail("finding the session", e))?;
        let mut user = HANDLE::default();
        WTSQueryUserToken(session, &mut user).map_err(|e| fail("nobody is signed in", e))?;
        let user = Owned(user);
        // An administrator's programs run with a limited token unless
        // raised; the full one is linked to it.
        let full = match token_info::<TOKEN_ELEVATION_TYPE>(user.0, TokenElevationType) {
            Some(kind) if elevated && kind == TokenElevationTypeLimited => {
                token_info::<TOKEN_LINKED_TOKEN>(user.0, TokenLinkedToken).map(|l| Owned(l.LinkedToken))
            }
            _ => None,
        };
        let token = full.as_ref().unwrap_or(&user).0;
        let mut env = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut env, Some(token), false).map_err(|e| fail("preparing the environment", e))?;
        let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut line: Vec<u16> = command.encode_utf16().chain([0]).collect();
        let mut process = PROCESS_INFORMATION::default();
        let started = CreateProcessAsUserW(
            Some(token),
            PCWSTR::null(),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT,
            Some(env),
            PCWSTR::null(),
            &startup,
            &mut process,
        );
        let _ = DestroyEnvironmentBlock(env);
        started.map_err(|e| fail(&format!("starting {command}"), e))?;
        drop((Owned(process.hProcess), Owned(process.hThread)));
        Ok(())
    }
}
