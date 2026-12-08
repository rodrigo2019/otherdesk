//! The Otherdesk service (Windows): installed once as administrator, it
//! keeps a screen host running as SYSTEM on the computer's own screen, so
//! paired computers can see and use it even locked, on the sign-in screen
//! or on a UAC prompt. Elsewhere, there is none.

use std::path::{Path, PathBuf};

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

/// Starts `exe` with `args` without waiting, as double-clicking it would:
/// the OS asks the person first when it needs administrator.
pub fn start(exe: &Path, args: &str) -> Result<()> {
    #[cfg(windows)]
    return crate::win32::service::start(exe, args);
    #[cfg(not(windows))]
    {
        let _ = (exe, args);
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
