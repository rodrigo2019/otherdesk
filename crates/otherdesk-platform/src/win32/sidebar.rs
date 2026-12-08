//! A paired computer in Explorer's navigation pane, at the same level as
//! This PC, opening the folder its files are shown in.
//!
//! This is how Windows lets cloud storage show up there ("Integrate a cloud
//! storage provider" in Microsoft's documentation): a folder shortcut class
//! registered for the signed-in person only, under `HKEY_CURRENT_USER`, and
//! listed in the desktop's namespace. Nothing needs administrator rights,
//! and nothing is loaded into Explorer but Windows' own folder shortcut.
//!
//! Explorer reads that list when it starts, so an entry stays for as long as
//! the computer is paired (its folder empty while it isn't connected): it
//! shows from the next time Explorer starts on, and is there whenever the
//! computer connects.

#![allow(unsafe_code)]

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::core::PCWSTR;

use super::winfsp::wide;

const CLASSES: &str = r"Software\Classes\CLSID";
const NAMESPACE: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";
const HIDE_ON_DESKTOP: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\NewStartPanel";
/// Windows' folder shortcut: a folder that shows another one.
const FOLDER_SHORTCUT: &str = "{0E5AAE11-A475-4c5b-AB00-C66DE400274E}";
/// Windows' icon of a computer on the network.
const ICON: &str = r"%SystemRoot%\System32\imageres.dll,-25";
/// After OneDrive (66), before Network (88).
const SORT_ORDER: u32 = 87;

/// Puts the computer `name` in the navigation pane, opening `target`; the
/// same entry again if it is there already. `key` (its folder's name) tells
/// computers apart.
pub(crate) fn add(key: &str, name: &str, target: &str) {
    let clsid = clsid_for(key);
    let class = format!(r"{CLASSES}\{clsid}");
    let added = (|| -> windows::core::Result<()> {
        set(&class, "", Value::Str(name))?;
        set(&class, "Otherdesk", Value::Dword(1))?;
        set(&class, "System.IsPinnedToNameSpaceTree", Value::Dword(1))?;
        set(&class, "SortOrderIndex", Value::Dword(SORT_ORDER))?;
        set(&format!(r"{class}\DefaultIcon"), "", Value::Expand(ICON))?;
        set(&format!(r"{class}\InProcServer32"), "", Value::Expand(r"%SystemRoot%\System32\shell32.dll"))?;
        set(&format!(r"{class}\Instance"), "CLSID", Value::Str(FOLDER_SHORTCUT))?;
        let bag = format!(r"{class}\Instance\InitPropertyBag");
        // Read-only folder: Windows then honors its desktop.ini.
        set(&bag, "Attributes", Value::Dword(0x11))?;
        set(&bag, "TargetFolderPath", Value::Expand(target))?;
        set(&format!(r"{class}\ShellFolder"), "FolderValueFlags", Value::Dword(0x28))?;
        set(&format!(r"{class}\ShellFolder"), "Attributes", Value::Dword(0xF080_004D))?;
        set(HIDE_ON_DESKTOP, &clsid, Value::Dword(1))?;
        set(&format!(r"{NAMESPACE}\{clsid}"), "", Value::Str(name))
    })();
    if let Err(e) = added {
        eprintln!("otherdesk: adding {name} to Explorer's navigation pane: {e}");
        remove(key);
        return;
    }
    refresh();
}

/// Whether the computer `key` has an entry.
pub(crate) fn has(key: &str) -> bool {
    let mut hkey = HKEY::default();
    let path = wide(&format!(r"{NAMESPACE}\{}", clsid_for(key)));
    let found = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), None, KEY_READ, &mut hkey) };
    if found == ERROR_SUCCESS {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
    }
    found == ERROR_SUCCESS
}

/// Takes the computer `key` out of the navigation pane.
pub(crate) fn remove(key: &str) {
    let clsid = clsid_for(key);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide(&format!(r"{NAMESPACE}\{clsid}")).as_ptr()));
        let _ = RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wide(HIDE_ON_DESKTOP).as_ptr()),
            PCWSTR(wide(&clsid).as_ptr()),
        );
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide(&format!(r"{CLASSES}\{clsid}")).as_ptr()));
    }
    refresh();
}

/// What Explorer opens to show the computer `key` through its entry.
pub(crate) fn shell_path(key: &str) -> String {
    format!("::{}", clsid_for(key))
}

/// The same computer gets the same entry each time.
fn clsid_for(key: &str) -> String {
    let hash = |seed: u64| {
        format!("otherdesk computer {}", key.to_lowercase())
            .bytes()
            .fold(seed, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3))
    };
    let (a, b) = (hash(0xCBF2_9CE4_8422_2325), hash(0x8422_2325_CBF2_9CE4));
    // Shaped as a version 4 GUID, made the same every time.
    format!(
        "{{{:08X}-{:04X}-4{:03X}-{:04X}-{:012X}}}",
        a >> 32,
        (a >> 16) & 0xFFFF,
        a & 0x0FFF,
        0x8000 | ((b >> 48) & 0x3FFF),
        b & 0xFFFF_FFFF_FFFF
    )
}

/// Tells Explorer its namespace changed; windows opened from now on show it.
fn refresh() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

enum Value<'a> {
    Str(&'a str),
    Expand(&'a str),
    Dword(u32),
}

fn set(key: &str, name: &str, value: Value) -> windows::core::Result<()> {
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wide(key).as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .ok()?;
    }
    let (kind, bytes): (REG_VALUE_TYPE, Vec<u8>) = match value {
        Value::Str(s) => (REG_SZ, wide(s).iter().flat_map(|c| c.to_le_bytes()).collect()),
        Value::Expand(s) => (REG_EXPAND_SZ, wide(s).iter().flat_map(|c| c.to_le_bytes()).collect()),
        Value::Dword(d) => (REG_DWORD, d.to_le_bytes().to_vec()),
    };
    let name = wide(name);
    let name = if name.len() == 1 { PCWSTR::null() } else { PCWSTR(name.as_ptr()) };
    let set = unsafe { RegSetValueExW(hkey, name, None, kind, Some(&bytes)) };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    set.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_computer_keeps_its_entry() {
        let a = clsid_for("DESKTOP-RODRIGO");
        assert_eq!(a, clsid_for("desktop-rodrigo"));
        assert_ne!(a, clsid_for("LAPTOP"));
        assert_eq!(a.len(), 38);
        assert!(a.starts_with('{') && a.ends_with('}'));
        assert_eq!(&a[15..16], "4");
    }
}
