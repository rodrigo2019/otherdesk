//! The Otherdesk service (Windows): installed once as administrator, it
//! keeps a screen host running as SYSTEM on the computer's own screen, so
//! paired computers can see and use it even locked, on the sign-in screen
//! or on a UAC prompt. Elsewhere, there is none.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(not(windows))]
use crate::PlatformError;
use crate::Result;

/// Whether it is installed.
pub fn installed() -> bool {
    #[cfg(windows)]
    return crate::win32::service::installed();
    #[cfg(not(windows))]
    false
}

/// Whether it is installed and running.
pub fn running() -> bool {
    #[cfg(windows)]
    return crate::win32::service::running();
    #[cfg(not(windows))]
    false
}

/// Installs (or updates) it with this program, for the person whose
/// Otherdesk folder is `home`, and starts it. Needs administrator.
pub fn install(home: &Path) -> Result<()> {
    #[cfg(windows)]
    return crate::win32::service::install(home);
    #[cfg(not(windows))]
    {
        let _ = home;
        Err(PlatformError::Unsupported)
    }
}

/// Stops and removes it. Needs administrator.
pub fn uninstall() -> Result<()> {
    #[cfg(windows)]
    return crate::win32::service::uninstall();
    #[cfg(not(windows))]
    Err(PlatformError::Unsupported)
}

/// Runs as the service, when Windows starts it; returns once stopped.
pub fn run(home: PathBuf) -> Result<()> {
    #[cfg(windows)]
    return crate::win32::service::run(home);
    #[cfg(not(windows))]
    {
        let _ = home;
        Err(PlatformError::Unsupported)
    }
}

/// Runs `exe` with `args` as administrator, after the OS asks the person,
/// and waits for it: its exit code.
pub fn run_elevated(exe: &Path, args: &str) -> Result<u32> {
    #[cfg(windows)]
    return crate::win32::service::run_elevated(exe, args);
    #[cfg(not(windows))]
    {
        let _ = (exe, args);
        Err(PlatformError::Unsupported)
    }
}

/// A program started here, which goes on by itself when this is dropped.
pub struct Started {
    #[cfg(windows)]
    process: crate::win32::service::Started,
}

impl Started {
    /// Waits up to `most` for it to end: its exit code, or `None` while it
    /// still runs.
    pub fn wait(&self, most: Duration) -> Option<u32> {
        #[cfg(windows)]
        return self.process.wait(most);
        #[cfg(not(windows))]
        {
            let _ = most;
            None
        }
    }
}

/// Starts the program in `held`, a file kept open so nobody changes it, as
/// double-clicking it would: the OS asks the person first when it needs
/// administrator.
pub fn start(held: &File, args: &str) -> Result<Started> {
    #[cfg(windows)]
    return crate::win32::service::path_of(held)
        .and_then(|exe| crate::win32::service::start(&exe, args))
        .map(|process| Started { process });
    #[cfg(not(windows))]
    {
        let _ = (held, args);
        Err(PlatformError::Unsupported)
    }
}

/// Starts the program in `held`, a file kept open so nobody changes it,
/// with this program's own rights and no window. It runs only once it is
/// known to be that file, not another put in its place.
pub fn start_held(held: &File, args: &str) -> Result<Started> {
    #[cfg(windows)]
    return crate::win32::service::start_held(held, args).map(|process| Started { process });
    #[cfg(not(windows))]
    {
        let _ = (held, args);
        Err(PlatformError::Unsupported)
    }
}

/// Starts `exe` with `args` as the person signed in on the computer's own
/// screen, in their session: only the service (SYSTEM) may.
pub fn start_for_signed_in_user(exe: &Path, args: &str) -> Result<()> {
    #[cfg(windows)]
    return crate::win32::service::start_for_signed_in_user(exe, args);
    #[cfg(not(windows))]
    {
        let _ = (exe, args);
        Err(PlatformError::Unsupported)
    }
}

/// Where setup installs Otherdesk (`%ProgramFiles%\Otherdesk`), the folder
/// the service runs from.
pub fn installed_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return crate::win32::service::installed_exe().parent().map(Path::to_path_buf);
    #[cfg(not(windows))]
    None
}

/// Where the service and the screen host write what they do.
pub fn log_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return Some(crate::win32::service::log_dir());
    #[cfg(not(windows))]
    None
}

/// [`log_dir`], made sure that only administrators and SYSTEM can change
/// what's in it. Needs administrator.
pub fn protected_log_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    return crate::win32::service::protected_log_dir();
    #[cfg(not(windows))]
    Err(PlatformError::Unsupported)
}

/// Where a setup that runs as SYSTEM is kept, which only administrators and
/// SYSTEM can change. Needs administrator.
pub fn protected_updates_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    return crate::win32::service::protected_updates_dir();
    #[cfg(not(windows))]
    Err(PlatformError::Unsupported)
}
