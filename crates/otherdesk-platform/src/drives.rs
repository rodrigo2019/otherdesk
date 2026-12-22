//! Drives: showing another computer's drives as a drive here, and the bits
//! of this computer's own drives that the standard library can't reach.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use otherdesk_proto::{FsError, FsOk, FsOp};

use crate::Result;

/// Where a mounted drive's files come from: another computer, answering
/// requests as in `otherdesk_proto`'s drives connection.
pub trait DriveSource: Send + Sync {
    /// Sends `op` (with `data`, the bytes of a write) and waits for the
    /// answer; the bytes of a read come back with it.
    fn call(&self, op: FsOp, data: &[u8]) -> std::result::Result<(FsOk, Vec<u8>), FsError>;
    /// Stops: calls being waited for fail now, and so does any after.
    fn close(&self) {}
}

/// A drive showing another computer's files. Dropping it removes the drive.
pub trait MountedDrive: Send {
    /// Where it is: a folder, or a drive like `Z:`.
    fn path(&self) -> String;
}

/// Shows other computers' drives here.
pub trait DriveMounter: Send + Sync {
    /// Shows `source`'s files as a new drive named `label`: the name of
    /// the computer they are on.
    fn mount(&self, label: &str, source: Arc<dyn DriveSource>) -> Result<Box<dyn MountedDrive>>;
    /// Opens a window on `path` in the file manager.
    fn show(&self, path: &str) -> Result<()>;
    /// Takes away whatever stays of the computer `label` between mounts
    /// (its place in the file manager), once it is no longer paired.
    fn forget(&self, _label: &str) {}
}

/// This system's way of showing other computers' drives, if it has one.
pub fn system_drive_mounter() -> Option<Arc<dyn DriveMounter>> {
    #[cfg(windows)]
    {
        Some(Arc::new(crate::win32::winfsp::WinFspMounter))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// This computer's drive letters, `C` and so on, drives that show other
/// computers included ([`shows_other_computer`] tells). Asks no drive, so it
/// never waits for one.
pub fn drive_letters() -> Vec<char> {
    #[cfg(windows)]
    {
        crate::win32::winfsp::drive_letters()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// The size of the disk `root` is on and how much of it is free.
pub fn disk_space(root: &Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        crate::win32::winfsp::disk_space(root)
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        None
    }
}

/// The name a drive was given (its volume label, like `OS`), if any.
pub fn drive_label(root: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        crate::win32::winfsp::drive_label(root)
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        None
    }
}

/// The folder other computers' files are shown in on this one, a folder
/// each, when they are (Explorer shows them next to This PC).
pub fn shown_computers_folder() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        crate::win32::winfsp::computers_folder()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// What tells the file or folder at `path` apart from every other, whatever
/// it is called there: the disk, and a number on it. Of a link, its own.
pub fn file_id(path: &Path) -> Option<(u32, u64)> {
    #[cfg(windows)]
    {
        crate::win32::winfsp::file_id(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Whether the drive or folder at `path` shows another computer's files.
/// Asks the drive, which may take a while when it is on a network.
pub fn shows_other_computer(path: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::win32::winfsp::shows_other_computer(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Sets a file's Windows attributes (read-only, hidden, system, archive).
pub fn set_attributes(path: &Path, attributes: u32) -> Result<()> {
    #[cfg(windows)]
    {
        crate::win32::winfsp::set_attributes(path, attributes)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, attributes);
        Err(crate::PlatformError::Unsupported)
    }
}

/// Whether the file, empty folder or link at `path` could be deleted now:
/// not when it isn't allowed, or a program keeps it from being deleted. A
/// link is looked at itself, not what it points to.
pub fn can_delete(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        crate::win32::winfsp::can_delete_here(path)
    }
    #[cfg(not(windows))]
    {
        std::fs::symlink_metadata(path).map(|_| ())
    }
}
