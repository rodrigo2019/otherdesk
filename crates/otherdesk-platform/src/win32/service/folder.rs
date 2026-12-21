//! Folders the service writes to as SYSTEM, which only administrators and
//! SYSTEM may change.
//!
//! Anyone may make folders in `%ProgramData%`, and a folder made there lets
//! everyone add files to it. So a folder used here is made with its own
//! permissions; one that is already there gets them, once it is known to be
//! a real folder that an administrator or SYSTEM made. Anything else in its
//! place (a link, a folder of someone else's) is set aside, never used.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SetKernelObjectSecurity,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, READ_CONTROL, WRITE_DAC,
};
use windows::core::{PCWSTR, PWSTR};

use super::{os, wide};
use crate::{PlatformError, Result};

/// Who a folder must belong to, and what it allows.
struct Rules<'a> {
    /// Its owner and permissions, in Windows' notation (SDDL).
    sddl: &'a str,
    /// The accounts whose files are trusted.
    trusted: &'a [&'a str],
}

/// Administrators own it; they and SYSTEM may do anything, everyone else
/// may read (the guide sends people to the logs). `P`: nothing more comes
/// from the folder above.
const ADMINISTRATORS: Rules<'static> = Rules {
    sddl: "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
    trusted: &[
        "S-1-5-18",
        "S-1-5-32-544",
        // TrustedInstaller, which owns much of Program Files.
        "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
    ],
};

/// The files worth keeping from a folder that is set aside, when an
/// administrator or SYSTEM wrote them: each a few characters.
const KEPT: [&str; 2] = [super::SAS_MARKER, "relaunch-app"];
const KEPT_MOST: u64 = 64;

/// Makes `path` a folder only administrators and SYSTEM may change, or
/// makes sure it is one. Needs administrator.
pub(super) fn protect(path: &Path) -> Result<()> {
    protect_by(path, &ADMINISTRATORS)
}

fn protect_by(path: &Path, rules: &Rules) -> Result<()> {
    let descriptor = Descriptor::new(rules.sddl)?;
    let fail = |e: io::Error| PlatformError::Os(format!("{} can't be made safe to use: {e}", path.display()));
    let mut held = None;
    for _ in 0..10 {
        match create(path, &descriptor) {
            Ok(()) => return Ok(()),
            Err(e) if is(&e, ERROR_ALREADY_EXISTS.0) => {}
            Err(e) => return Err(fail(e)),
        }
        // Not shared for writing: nobody else may be in the middle of
        // adding something, nor keep a way to once it is protected.
        let folder = OpenOptions::new()
            .access_mode(FILE_GENERIC_READ.0 | READ_CONTROL.0 | WRITE_DAC.0)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path);
        match folder {
            Ok(folder) if is_real_folder(&folder) && belongs_to(&folder, rules.trusted) => {
                descriptor.apply(&folder)?;
                return remove_strangers(path, rules.trusted).map_err(fail);
            }
            // Someone else's or a link: let go of, to be renamed.
            Ok(folder) => drop(folder),
            // Closed even to administrators.
            Err(e) if is(&e, ERROR_ACCESS_DENIED.0) => {}
            Err(e) if is(&e, ERROR_FILE_NOT_FOUND.0) => continue,
            Err(e) if is(&e, ERROR_SHARING_VIOLATION.0) => {
                held = Some(e);
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(e) => return Err(fail(e)),
        }
        let aside = set_aside(path).map_err(fail)?;
        create(path, &descriptor).map_err(fail)?;
        keep_from(&aside, path, rules.trusted);
        return Ok(());
    }
    Err(fail(held.unwrap_or_else(|| io::Error::other("something keeps changing it"))))
}

fn is(e: &io::Error, code: u32) -> bool {
    e.raw_os_error() == Some(code as i32)
}

/// Makes the folder with its permissions at once; fails when anything is
/// already there.
fn create(path: &Path, descriptor: &Descriptor) -> io::Result<()> {
    let name = wide(&path.display().to_string());
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: a zero-terminated name and a descriptor that outlive the call.
    unsafe { CreateDirectoryW(PCWSTR(name.as_ptr()), Some(&attributes)) }.map_err(|_| io::Error::last_os_error())
}

fn is_real_folder(file: &File) -> bool {
    file.metadata().is_ok_and(|m| {
        m.file_attributes() & FILE_ATTRIBUTE_DIRECTORY.0 != 0
            && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
    })
}

fn belongs_to(file: &File, accounts: &[&str]) -> bool {
    owner(file).is_some_and(|o| accounts.contains(&o.as_str()))
}

/// The SID of `file`'s owner, as text.
fn owner(file: &File) -> Option<String> {
    let mut sid = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: a file held open; the descriptor Windows allocates, which
    // `sid` points into, is freed when `_descriptor` goes.
    unsafe {
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut sid),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()
        .ok()?;
        let _descriptor = Descriptor(descriptor);
        sid_text(sid)
    }
}

/// A SID as text (`S-1-5-18`).
///
/// # Safety
/// `sid` must point at a valid SID.
pub(super) unsafe fn sid_text(sid: PSID) -> Option<String> {
    let mut text = PWSTR::null();
    // SAFETY: a valid SID, passed on to the caller; the text Windows
    // allocates is freed once copied.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text).ok()?;
        let copy = text.to_string().ok();
        LocalFree(Some(HLOCAL(text.0.cast())));
        copy
    }
}

/// Opens whatever is at `path` itself, never what it links to.
fn open_itself(path: &Path, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
}

fn is_link(file: &File) -> bool {
    file.metadata().map_or(true, |m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
}

/// Removes what others put in `folder` while they still could: links, and
/// anything that isn't a trusted account's.
fn remove_strangers(folder: &Path, trusted: &[&str]) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        // Only its attributes and owner: works while a program writes to it.
        let access = READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0;
        let ours = open_itself(&path, access).is_ok_and(|f| !is_link(&f) && belongs_to(&f, trusted));
        if ours {
            continue;
        }
        // The entry's own attributes: a link to a folder is removed as the
        // link it is.
        let attributes = entry.metadata()?.file_attributes();
        let folder = attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        let link = attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
        match (folder, link) {
            (true, false) => fs::remove_dir_all(&path)?,
            (true, true) => fs::remove_dir(&path)?,
            (false, _) => fs::remove_file(&path)?,
        }
    }
    Ok(())
}

/// Renames what is at `path` out of the way: where it went.
fn set_aside(path: &Path) -> io::Result<PathBuf> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let aside = path.with_file_name(format!("{name}.set-aside-{secs}"));
    fs::rename(path, &aside)?;
    Ok(aside)
}

/// Copies [`KEPT`] from a folder set aside, as far as they can be trusted.
fn keep_from(aside: &Path, path: &Path, trusted: &[&str]) {
    if !open_itself(aside, FILE_GENERIC_READ.0).is_ok_and(|f| is_real_folder(&f)) {
        return;
    }
    for name in KEPT {
        let Ok(file) = open_itself(&aside.join(name), FILE_GENERIC_READ.0) else { continue };
        if is_link(&file) || !belongs_to(&file, trusted) {
            continue;
        }
        let mut text = Vec::new();
        if file.take(KEPT_MOST).read_to_end(&mut text).is_ok() {
            let _ = fs::write(path.join(name), text);
        }
    }
}

/// A security descriptor Windows allocated.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn new(sddl: &str) -> Result<Self> {
        let text = wide(sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a zero-terminated string, and somewhere for the
        // descriptor, freed when dropped.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(text.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(|e| os("reading its permissions", e))?;
        Ok(Descriptor(descriptor))
    }

    /// Gives an open folder these permissions, itself only: what's in it
    /// keeps its own.
    fn apply(&self, folder: &File) -> Result<()> {
        // SAFETY: a folder held open for changing them, and a valid descriptor.
        unsafe { SetKernelObjectSecurity(HANDLE(folder.as_raw_handle()), DACL_SECURITY_INFORMATION, self.0) }
            .map_err(|e| os("protecting the folder", e))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: memory Windows allocated for this, freed once.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

#[cfg(test)]
mod tests {
    use super::super::Scratch;
    use super::*;

    /// The account the tests run as stands in for administrators: only an
    /// administrator may give a folder to them.
    fn me(dir: &Path) -> String {
        let probe = dir.join("probe");
        fs::write(&probe, b"").unwrap();
        let me = owner(&File::open(&probe).unwrap()).unwrap();
        fs::remove_file(probe).unwrap();
        me
    }

    fn sddl(me: &str) -> String {
        format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{me})(A;OICI;0x1200a9;;;BU)")
    }

    /// Who `path`'s permissions name, and whether any come from above.
    fn permissions(path: &Path) -> String {
        let out = std::process::Command::new("icacls").arg(path).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn link_to_folder(link: &Path, target: &Path) {
        let made =
            std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    fn aside(dir: &Path) -> Option<PathBuf> {
        fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().contains(".set-aside-"))
    }

    #[test]
    fn a_new_folder_takes_nothing_from_the_one_above() {
        let dir = Scratch::new();
        let me = me(dir.path());
        let folder = dir.path().join("Otherdesk");
        let rules = Rules { sddl: &sddl(&me), trusted: &[&me] };
        protect_by(&folder, &rules).unwrap();
        assert!(!permissions(&folder).contains("(I)"), "{}", permissions(&folder));
        // Again, as every start of the service does.
        fs::write(folder.join("service.log"), b"x").unwrap();
        protect_by(&folder, &rules).unwrap();
        assert!(folder.join("service.log").exists());
        assert_eq!(aside(dir.path()), None);
    }

    #[test]
    fn a_folder_already_there_is_protected_and_keeps_its_files() {
        let dir = Scratch::new();
        let me = me(dir.path());
        let folder = dir.path().join("Otherdesk");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("service.log"), b"kept").unwrap();
        assert!(permissions(&folder).contains("(I)"));
        // A log being written doesn't get in the way.
        let writing = OpenOptions::new().append(true).open(folder.join("service.log")).unwrap();
        protect_by(&folder, &Rules { sddl: &sddl(&me), trusted: &[&me] }).unwrap();
        drop(writing);
        assert!(!permissions(&folder).contains("(I)"), "{}", permissions(&folder));
        assert_eq!(fs::read(folder.join("service.log")).unwrap(), b"kept");
    }

    #[test]
    fn a_link_in_its_place_is_never_followed() {
        let dir = Scratch::new();
        let me = me(dir.path());
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("mine.txt"), b"x").unwrap();
        let folder = dir.path().join("Otherdesk");
        link_to_folder(&folder, &elsewhere);
        protect_by(&folder, &Rules { sddl: &sddl(&me), trusted: &[&me] }).unwrap();
        assert!(is_real_folder(&open_itself(&folder, FILE_GENERIC_READ.0).unwrap()));
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        assert!(elsewhere.join("mine.txt").exists());
    }

    #[test]
    fn a_folder_of_someone_elses_is_set_aside() {
        let dir = Scratch::new();
        let me = me(dir.path());
        let folder = dir.path().join("Otherdesk");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("relaunch-app"), b"0.6.2").unwrap();
        // Only SYSTEM's are trusted here, and these aren't.
        protect_by(&folder, &Rules { sddl: &sddl(&me), trusted: &["S-1-5-18"] }).unwrap();
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        assert!(aside(dir.path()).unwrap().join("relaunch-app").exists());
    }

    #[test]
    fn what_administrators_noted_survives_setting_a_folder_aside() {
        let dir = Scratch::new();
        let me = me(dir.path());
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        fs::write(old.join("relaunch-app"), b"0.6.2").unwrap();
        fs::write(old.join("other"), b"x").unwrap();
        keep_from(&old, &new, &["S-1-5-18"]);
        assert_eq!(fs::read_dir(&new).unwrap().count(), 0);
        keep_from(&old, &new, &[&me]);
        assert_eq!(fs::read(new.join("relaunch-app")).unwrap(), b"0.6.2");
        assert!(!new.join("other").exists());
    }

    #[test]
    fn what_others_put_in_it_goes() {
        let dir = Scratch::new();
        let me = me(dir.path());
        let (folder, elsewhere) = (dir.path().join("Otherdesk"), dir.path().join("elsewhere"));
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("mine.txt"), b"x").unwrap();
        fs::write(folder.join("service.log"), b"x").unwrap();
        link_to_folder(&folder.join("updates"), &elsewhere);
        remove_strangers(&folder, &[&me]).unwrap();
        assert!(folder.join("service.log").exists());
        assert!(!folder.join("updates").exists());
        assert!(elsewhere.join("mine.txt").exists());
        remove_strangers(&folder, &["S-1-5-18"]).unwrap();
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_someone_is_adding_to_is_refused() {
        let dir = Scratch::new();
        let me = me(dir.path());
        let folder = dir.path().join("Otherdesk");
        fs::create_dir(&folder).unwrap();
        // FILE_ADD_FILE, as a program about to put a file in it holds it.
        let _adding = open_itself(&folder, 0x2).unwrap();
        protect_by(&folder, &Rules { sddl: &sddl(&me), trusted: &[&me] }).expect_err("held by someone else");
    }

    #[test]
    fn administrators_rules_are_readable() {
        Descriptor::new(ADMINISTRATORS.sddl).unwrap();
    }
}
