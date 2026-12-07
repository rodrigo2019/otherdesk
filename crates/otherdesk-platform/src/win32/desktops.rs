//! Windows virtual desktops, read from where Explorer keeps them in the
//! registry (what PowerToys reads too), which works on every Windows that
//! has them. Making and removing desktops needs Explorer's internal
//! interface instead: see [`super::shell`].
//!
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops`
//! holds `VirtualDesktopIDs` (16-byte GUIDs, in order) and
//! `CurrentVirtualDesktop`; `Desktops\{GUID}\Name` holds names people gave.

#![allow(unsafe_code)]

use std::time::Duration;

use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, KEY_READ, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, REG_VALUE_TYPE,
    RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegNotifyChangeKeyValue, RegOpenKeyExW,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR, w};

use crate::Result;
use crate::clipboard::os_error;
use std::sync::Arc;

use crate::desktops::{Desktop, DesktopEditor, DesktopId, Desktops};

const KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops");

pub(crate) struct WindowsDesktops {
    key: HKEY,
    changed: HANDLE,
}

// SAFETY: a registry key handle and an event handle may be used from any
// thread; we only use them from one at a time (`&mut self`).
unsafe impl Send for WindowsDesktops {}

impl WindowsDesktops {
    pub fn new() -> Result<Self> {
        let mut key = HKEY::default();
        // SAFETY: opens a key under HKCU into `key`.
        check(unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, KEY, Some(0), KEY_READ | KEY_NOTIFY, &mut key) })
            .map_err(|e| os_error("reading the virtual desktops", e))?;
        // SAFETY: an unnamed auto-reset event.
        let changed = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| os_error("watching the virtual desktops", e))?;
        Ok(WindowsDesktops { key, changed })
    }

    fn binary(&self, value: PCWSTR) -> Option<Vec<u8>> {
        let mut len = 0u32;
        // SAFETY: asks for the size, then reads into a buffer that size.
        unsafe {
            check(RegGetValueW(self.key, None, value, RRF_RT_REG_BINARY, None, None, Some(&mut len))).ok()?;
            let mut buf = vec![0u8; len as usize];
            check(RegGetValueW(
                self.key,
                None,
                value,
                RRF_RT_REG_BINARY,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            ))
            .ok()?;
            buf.truncate(len as usize);
            Some(buf)
        }
    }

    fn name(&self, id: &DesktopId) -> Option<String> {
        let sub = HSTRING::from(format!(r"Desktops\{}", id.0));
        let mut len = 0u32;
        let mut kind = REG_VALUE_TYPE::default();
        // SAFETY: as in `binary`, for a string value of a subkey.
        unsafe {
            check(RegGetValueW(self.key, &sub, w!("Name"), RRF_RT_REG_SZ, Some(&mut kind), None, Some(&mut len)))
                .ok()?;
            let mut buf = vec![0u16; (len as usize).div_ceil(2)];
            check(RegGetValueW(
                self.key,
                &sub,
                w!("Name"),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            ))
            .ok()?;
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let name = String::from_utf16_lossy(&buf[..end]);
            (!name.trim().is_empty()).then_some(name)
        }
    }

    fn ids(&self) -> Vec<DesktopId> {
        self.binary(w!("VirtualDesktopIDs"))
            .map(|b| b.as_chunks::<16>().0.iter().map(guid).collect())
            .unwrap_or_default()
    }
}

impl Drop for WindowsDesktops {
    fn drop(&mut self) {
        // SAFETY: closes handles we opened and nothing else uses.
        unsafe {
            let _ = RegCloseKey(self.key);
            let _ = windows::Win32::Foundation::CloseHandle(self.changed);
        }
    }
}

impl Desktops for WindowsDesktops {
    fn list(&mut self) -> Result<Vec<Desktop>> {
        let mut ids = self.ids();
        // Before the first switch Windows may not have written the list.
        if ids.is_empty() {
            ids.push(self.current()?);
        }
        Ok(ids
            .into_iter()
            .enumerate()
            .map(|(i, id)| Desktop { name: self.name(&id).unwrap_or_else(|| format!("Desktop {}", i + 1)), id })
            .collect())
    }

    fn current(&mut self) -> Result<DesktopId> {
        match self.binary(w!("CurrentVirtualDesktop")) {
            Some(b) if b.len() == 16 => Ok(guid(b[..16].try_into().expect("16 bytes"))),
            // Only one desktop so far: call it by the one ID there is.
            _ => Ok(self.ids().into_iter().next().unwrap_or_else(|| DesktopId("{default}".into()))),
        }
    }

    fn wait_change(&mut self, timeout: Duration) -> Result<()> {
        // SAFETY: asks Windows to signal our event on the next change under
        // the key (one-shot), then waits for it.
        unsafe {
            check(RegNotifyChangeKeyValue(
                self.key,
                true,
                REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_CHANGE_NAME,
                Some(self.changed),
                true,
            ))
            .map_err(|e| os_error("watching the virtual desktops", e))?;
            WaitForSingleObject(self.changed, u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX));
        }
        Ok(())
    }

    fn editor(&self) -> Option<Arc<dyn DesktopEditor>> {
        super::shell::supported().then(|| Arc::new(ShellEditor) as Arc<dyn DesktopEditor>)
    }
}

struct ShellEditor;

impl DesktopEditor for ShellEditor {
    fn create(&self, name: &str) -> Result<DesktopId> {
        super::shell::create(name)
    }

    fn rename(&self, id: &DesktopId, name: &str) -> Result<()> {
        super::shell::rename(id, name)
    }

    fn remove(&self, id: &DesktopId) -> Result<()> {
        super::shell::remove(id)
    }
}

fn check(e: WIN32_ERROR) -> windows::core::Result<()> {
    if e == ERROR_SUCCESS { Ok(()) } else { Err(e.into()) }
}

/// A GUID as Windows writes it, from its 16 bytes in memory order.
fn guid(b: &[u8; 16]) -> DesktopId {
    let d1 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let d2 = u16::from_le_bytes([b[4], b[5]]);
    let d3 = u16::from_le_bytes([b[6], b[7]]);
    DesktopId(format!(
        "{{{d1:08X}-{d2:04X}-{d3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guids_read_as_windows_writes_them() {
        let bytes = [0xD1, 0x68, 0xB6, 0xDD, 0xEB, 0x31, 0x8B, 0x44, 0xA3, 0x6A, 0xD6, 0x41, 0xDE, 0x4A, 0xF8, 0xD1];
        assert_eq!(guid(&bytes).0, "{DDB668D1-31EB-448B-A36A-D641DE4AF8D1}");
    }

    #[test]
    fn this_computer_has_a_current_desktop_in_its_list() {
        let mut d = WindowsDesktops::new().unwrap();
        let current = d.current().unwrap();
        assert!(d.list().unwrap().iter().any(|x| x.id == current), "{current:?}");
    }
}
