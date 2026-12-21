//! Starting a program from a file held open, and waiting for it.

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GETFINALPATHNAMEBYHANDLE_FLAGS, GetFileInformationByHandle, GetFinalPathNameByHandleW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, GetExitCodeProcess, PROCESS_INFORMATION, PROCESS_NAME_WIN32,
    QueryFullProcessImageNameW, ResumeThread, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use super::{os, wide};
use crate::win32::session::Owned;
use crate::{PlatformError, Result};

/// A program this one started.
pub(crate) struct Started(pub(super) Owned);

impl Started {
    /// Waits up to `most` for it to end: its exit code, or `None` while it
    /// still runs.
    pub(crate) fn wait(&self, most: Duration) -> Option<u32> {
        if self.0.0.is_invalid() {
            // Started, but Windows gave nothing to follow it with.
            std::thread::sleep(most);
            return None;
        }
        let most = u32::try_from(most.as_millis()).unwrap_or(u32::MAX - 1);
        let mut code = 0;
        // SAFETY: a process handle this owns and somewhere to write.
        unsafe {
            if WaitForSingleObject(self.0.0, most) != WAIT_OBJECT_0 {
                return None;
            }
            GetExitCodeProcess(self.0.0, &mut code).ok()?;
        }
        Some(code)
    }
}

/// Where an open file really is, whatever links led to it.
pub(crate) fn path_of(file: &File) -> Result<PathBuf> {
    let mut name = vec![0u16; 1024];
    loop {
        // SAFETY: a file held open and a buffer with its length.
        let len = unsafe {
            GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut name, GETFINALPATHNAMEBYHANDLE_FLAGS(0))
        } as usize;
        match len {
            0 => return Err(os("finding where the file is", windows::core::Error::from_thread())),
            n if n > name.len() => name.resize(n, 0),
            n => return Ok(PathBuf::from(plain(&String::from_utf16_lossy(&name[..n])))),
        }
    }
}

/// A path as programs take it, from the `\\?\` one Windows answers.
fn plain(path: &str) -> String {
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
}

/// Which file it is: its disk and its number there.
fn identity(file: &File) -> Result<(u32, u64)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: a file held open and somewhere to write.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|e| os("identifying the file", e))?;
    Ok((info.dwVolumeSerialNumber, (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow)))
}

/// Starts the program in `held`, a file kept open so it can't change, with
/// `args` and the rights this program has: never another one that took its
/// place on the way there.
pub(crate) fn start_held(held: &File, args: &str) -> Result<Started> {
    start_if_same(&path_of(held)?, held, args)
}

/// Starts `exe`, and lets it run only once it is known to be `held`.
fn start_if_same(exe: &Path, held: &File, args: &str) -> Result<Started> {
    let name = wide(&exe.display().to_string());
    let mut line = wide(&format!("\"{}\" {args}", exe.display()));
    let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: strings that outlive the call; the handles are closed when
    // dropped.
    let (process, thread) = unsafe {
        CreateProcessW(
            PCWSTR(name.as_ptr()),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_SUSPENDED | CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup,
            &mut process,
        )
        .map_err(|e| os(&format!("starting {}", exe.display()), e))?;
        (Owned(process.hProcess), Owned(process.hThread))
    };
    let same = image(process.0).and_then(|running| Ok(identity(&running)? == identity(held)?));
    // SAFETY: the process and thread just made, which nothing has run in.
    unsafe {
        if !matches!(same, Ok(true)) {
            let _ = TerminateProcess(process.0, 1);
            return Err(same
                .err()
                .unwrap_or_else(|| PlatformError::Os(format!("{} was replaced by another program", exe.display()))));
        }
        if ResumeThread(thread.0) == u32::MAX {
            let e = windows::core::Error::from_thread();
            let _ = TerminateProcess(process.0, 1);
            return Err(os(&format!("starting {}", exe.display()), e));
        }
    }
    Ok(Started(process))
}

/// The file a process runs.
fn image(process: HANDLE) -> Result<File> {
    let mut name = vec![0u16; 32 * 1024];
    let mut len = name.len() as u32;
    // SAFETY: a process this started, and a buffer with its length.
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut len) }
        .map_err(|e| os("finding what was started", e))?;
    let path = String::from_utf16_lossy(&name[..len as usize]);
    File::open(&path).map_err(|e| PlatformError::Os(format!("opening {path}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::super::Scratch;
    use super::*;

    fn cmd() -> PathBuf {
        PathBuf::from(std::env::var_os("ComSpec").unwrap())
    }

    #[test]
    fn the_file_held_is_the_one_that_runs() {
        let dir = Scratch::new();
        let exe = dir.path().join("a program.exe");
        std::fs::copy(cmd(), &exe).unwrap();
        let held = File::open(&exe).unwrap();
        let started = start_held(&held, "/c exit 7").unwrap();
        assert_eq!(started.wait(Duration::from_secs(30)), Some(7));
    }

    #[test]
    fn another_file_in_its_place_never_runs() {
        let dir = Scratch::new();
        let (exe, other, ran) = (dir.path().join("a.exe"), dir.path().join("b.exe"), dir.path().join("ran"));
        std::fs::copy(cmd(), &exe).unwrap();
        std::fs::copy(cmd(), &other).unwrap();
        let held = File::open(&exe).unwrap();
        let args = format!("/c echo x> \"{}\"", ran.display());
        assert!(start_if_same(&other, &held, &args).is_err());
        assert!(!ran.exists());
    }

    #[test]
    fn a_file_reached_through_a_link_is_named_where_it_is() {
        let dir = Scratch::new();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("x.exe"), b"x").unwrap();
        let made =
            std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&real).output().unwrap();
        assert!(made.status.success());
        let path = path_of(&File::open(link.join("x.exe")).unwrap()).unwrap();
        assert!(path.ends_with(r"real\x.exe"), "{}", path.display());
    }

    #[test]
    fn paths_lose_the_prefix_programs_do_not_take() {
        assert_eq!(plain(r"\\?\C:\a\b.exe"), r"C:\a\b.exe");
        assert_eq!(plain(r"\\?\UNC\server\share\b.exe"), r"\\server\share\b.exe");
        assert_eq!(plain(r"C:\a"), r"C:\a");
    }
}
