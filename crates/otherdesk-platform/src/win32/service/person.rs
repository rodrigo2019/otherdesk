//! Whose computer screen it is. The service is installed for one person:
//! it uses their Otherdesk folder, so the computers they paired are the ones
//! that see the screen. Someone else's session isn't theirs to show.
//!
//! The screens nobody's things are on are always shown: signing in, and any
//! locked session. That's how that person gets in from away, also when
//! someone else was the last to use the computer.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_NO_TOKEN, ERROR_SUCCESS, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TOKEN_USER, TokenUser};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSQueryUserToken, WTSSessionInfoEx,
    WTSUserName,
};
use windows::core::{PCWSTR, PWSTR, w};

use super::folder::sid_text;
use super::wide;
use crate::win32::session::Owned;

/// Who has the computer's screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum OnScreen {
    /// The sign-in screen.
    Nobody,
    Person {
        sid: String,
        locked: bool,
    },
    /// Windows didn't say.
    Unknown,
}

/// Whether the screen host of `owner` (a SID; `None` when their folder is
/// nobody's in particular) may show the screen now. `None`: no telling, so
/// things stay as they are.
pub(super) fn may_show(owner: Option<&str>, screen: &OnScreen) -> Option<bool> {
    let Some(owner) = owner else { return Some(true) };
    match screen {
        OnScreen::Nobody => Some(true),
        OnScreen::Person { sid, locked } => Some(*locked || sid == owner),
        OnScreen::Unknown => None,
    }
}

/// Who has session `session`. Needs SYSTEM.
pub(super) fn on_screen(session: u32) -> OnScreen {
    let mut token = HANDLE::default();
    // SAFETY: somewhere to write the token, closed when dropped.
    match unsafe { WTSQueryUserToken(session, &mut token) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_NO_TOKEN.to_hresult() => return OnScreen::Nobody,
        // The sign-in screen has to show whatever the reason: a session
        // without a name is nobody's either.
        Err(_) if has_no_name(session) => return OnScreen::Nobody,
        Err(_) => return OnScreen::Unknown,
    }
    let token = Owned(token);
    match user_of(token.0) {
        Some(sid) => OnScreen::Person { sid, locked: locked(session) },
        None => OnScreen::Unknown,
    }
}

/// The SID of a token's user.
fn user_of(token: HANDLE) -> Option<String> {
    // TOKEN_USER points into the bytes after it.
    let mut buf = [0u64; 32];
    let mut len = 0;
    // SAFETY: a buffer big enough for a user and its SID, aligned for the
    // pointer in it.
    unsafe {
        let size = size_of_val(&buf) as u32;
        GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), size, &mut len).ok()?;
        sid_text((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

/// Whether Windows says that nobody is signed in to a session.
fn has_no_name(session: u32) -> bool {
    let mut name = PWSTR::null();
    let mut len = 0;
    // SAFETY: Windows allocates the zero-terminated answer, freed once read.
    unsafe {
        if WTSQuerySessionInformationW(None, session, WTSUserName, &mut name, &mut len).is_err() {
            return false;
        }
        let empty = name.is_null() || *name.0 == 0;
        WTSFreeMemory(name.0.cast());
        empty
    }
}

/// Whether a session is locked: not, when Windows doesn't say.
fn locked(session: u32) -> bool {
    let mut info = PWSTR::null();
    let mut len = 0;
    // SAFETY: Windows allocates the answer, read only when it is long
    // enough and freed once read.
    unsafe {
        if WTSQuerySessionInformationW(None, session, WTSSessionInfoEx, &mut info, &mut len).is_err() {
            return false;
        }
        let answer = info.0.cast::<WTSINFOEXW>();
        let locked = len as usize >= size_of::<WTSINFOEXW>()
            && (*answer).Level == 1
            && (*answer).Data.WTSInfoExLevel1.SessionFlags as u32 == WTS_SESSIONSTATE_LOCK;
        WTSFreeMemory(info.0.cast());
        locked
    }
}

/// The SID of the person whose folder `home` is in (`C:\Users\<name>\...`),
/// or `None` when it is in nobody's: anyone's screen is shown then.
pub(super) fn whose(home: &Path) -> Option<String> {
    owner_among(home, &people())
}

fn owner_among(home: &Path, people: &[(String, PathBuf)]) -> Option<String> {
    let parts =
        |p: &Path| -> Vec<String> { p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect() };
    let home = parts(home);
    people.iter().find(|(_, folder)| home.starts_with(&parts(folder))).map(|(sid, _)| sid.clone())
}

/// Everyone with a folder on this computer: their SID and that folder.
fn people() -> Vec<(String, PathBuf)> {
    const LIST: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList");
    let mut people = Vec::new();
    let mut list = HKEY::default();
    // SAFETY: a key opened and closed here; buffers with their lengths.
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, LIST, None, KEY_READ, &mut list) != ERROR_SUCCESS {
            return people;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(list, i, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None) != ERROR_SUCCESS
            {
                break;
            }
            let sid = String::from_utf16_lossy(&name[..len as usize]);
            if !is_person(&sid) {
                continue;
            }
            let mut folder = [0u16; 1024];
            let mut bytes = size_of_val(&folder) as u32;
            let key = wide(&sid);
            // Its variables (%SystemDrive%) are filled in.
            let read = RegGetValueW(
                list,
                PCWSTR(key.as_ptr()),
                w!("ProfileImagePath"),
                RRF_RT_REG_SZ,
                None,
                Some(folder.as_mut_ptr().cast()),
                Some(&mut bytes),
            );
            if read == ERROR_SUCCESS {
                let len = folder.iter().position(|&c| c == 0).unwrap_or(folder.len());
                people.push((sid, PathBuf::from(String::from_utf16_lossy(&folder[..len]))));
            }
        }
        let _ = RegCloseKey(list);
    }
    people
}

/// Whether a SID is a person's account, of this computer, a domain or
/// Microsoft Entra: not a service's, nor the `.bak` of a broken profile.
fn is_person(sid: &str) -> bool {
    (sid.starts_with("S-1-5-21-") || sid.starts_with("S-1-12-1-")) && !sid.contains('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANA: &str = "S-1-5-21-1-2-3-1001";
    const BIA: &str = "S-1-5-21-1-2-3-1002";

    fn person(sid: &str, locked: bool) -> OnScreen {
        OnScreen::Person { sid: sid.into(), locked }
    }

    #[test]
    fn only_their_own_session_is_shown_once_unlocked() {
        assert_eq!(may_show(Some(ANA), &person(ANA, false)), Some(true));
        assert_eq!(may_show(Some(ANA), &person(ANA, true)), Some(true));
        assert_eq!(may_show(Some(ANA), &person(BIA, false)), Some(false));
    }

    #[test]
    fn they_can_sign_in_whoever_used_the_computer_last() {
        assert_eq!(may_show(Some(ANA), &OnScreen::Nobody), Some(true));
        assert_eq!(may_show(Some(ANA), &person(BIA, true)), Some(true));
    }

    #[test]
    fn no_telling_changes_nothing() {
        assert_eq!(may_show(Some(ANA), &OnScreen::Unknown), None);
        // A folder that is nobody's in particular shows any session.
        assert_eq!(may_show(None, &person(BIA, false)), Some(true));
        assert_eq!(may_show(None, &OnScreen::Unknown), Some(true));
    }

    #[test]
    fn a_folder_is_the_person_whose_profile_it_is_in() {
        let people =
            [(ANA.to_owned(), PathBuf::from(r"C:\Users\ana")), (BIA.to_owned(), PathBuf::from(r"C:\Users\ana.b"))];
        let whose = |p: &str| owner_among(Path::new(p), &people);
        assert_eq!(whose(r"c:\users\ANA\AppData\Roaming\Otherdesk").as_deref(), Some(ANA));
        assert_eq!(whose(r"C:\Users\ana.b\AppData\Roaming\Otherdesk").as_deref(), Some(BIA));
        assert_eq!(whose(r"C:\Users\anabel\AppData\Roaming\Otherdesk"), None);
        assert_eq!(whose(r"D:\Otherdesk"), None);
    }

    #[test]
    fn services_are_not_people() {
        assert!(is_person(ANA));
        assert!(is_person("S-1-12-1-1-2-3-4"));
        assert!(!is_person("S-1-5-18"));
        assert!(!is_person("S-1-5-21-1-2-3-1001.bak"));
    }

    #[test]
    fn session_zero_is_nobodys() {
        // Services' session, on every computer: no one signs in to it.
        assert!(has_no_name(0));
        assert!(!has_no_name(u32::MAX - 1), "a session there isn't is no sign-in screen");
    }

    #[test]
    fn this_computer_knows_whose_folder_ours_is() {
        let Some(home) = std::env::var_os("USERPROFILE") else { return };
        let mut token = HANDLE::default();
        // SAFETY: this program's own token, closed when dropped.
        unsafe {
            use windows::Win32::Security::TOKEN_QUERY;
            use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).unwrap();
        }
        let me = user_of(Owned(token).0);
        assert!(me.is_some());
        // Not for accounts without a profile of their own (a build service).
        if let Some(owner) = whose(Path::new(&home)) {
            assert_eq!(Some(owner), me);
        }
    }
}
