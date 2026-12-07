//! Drives: showing another computer's drives as a drive here, and the bits
//! of this computer's own drives that the standard library can't reach.

use std::path::Path;
use std::sync::Arc;

use otherdesk_proto::{FsError, FsOk, FsOp};

use crate::Result;

/// Where a mounted drive's files come from: another computer, answering
/// requests as in `otherdesk_proto`'s drives connection.
pub trait DriveSource: Send + Sync {
    /// Sends `op` (with `data`, the bytes of a write) and waits for the
    /// answer; the bytes of a read come back with it.
    fn call(&self, op: FsOp, data: &[u8]) -> std::result::Result<(FsOk, Vec<u8>), FsError>;
}

/// A drive showing another computer's files. Dropping it removes the drive.
pub trait MountedDrive: Send {
    /// Where it is, like `Z:`.
    fn path(&self) -> String;
}

/// Shows other computers' drives here.
pub trait DriveMounter: Send + Sync {
    /// Shows `source`'s files as a new drive named `label`.
    fn mount(&self, label: &str, source: Arc<dyn DriveSource>) -> Result<Box<dyn MountedDrive>>;
    /// Opens a window on `path` in the file manager.
    fn show(&self, path: &str) -> Result<()>;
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

/// This computer's drive letters, `C` and so on, without drives that show
/// other computers (which would loop back through them).
pub fn local_drives() -> Vec<char> {
    #[cfg(windows)]
    {
        crate::win32::winfsp::local_drives()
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
