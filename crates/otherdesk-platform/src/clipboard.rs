//! The system clipboard: what is on it, and noticing when that changes.

use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::{PlatformError, Result};

/// What the clipboard holds, in the forms Otherdesk shares.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ClipData {
    Text(String),
    Image(Image),
    /// Files and folders copied in the file manager, as full paths.
    Files(Vec<PathBuf>),
}

/// An image as 8-bit RGBA pixels, row by row from the top left.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Image({}x{})", self.width, self.height)
    }
}

/// A file or folder that can be pasted although it isn't on this computer:
/// its contents are read from a [`FileSource`] only when it is pasted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualFile {
    /// Relative path, folders separated by `/`. Folders come before what is
    /// in them.
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Where the contents of virtual files come from.
pub trait FileSource: Send + Sync {
    /// Reads file `index` (in the list given with it) from byte `offset` on.
    fn open(&self, index: usize, offset: u64) -> std::io::Result<Box<dyn Read + Send>>;
}

pub trait Clipboard: Send {
    /// A number that changes whenever anything (us included) puts something
    /// new on the clipboard. Cheap enough to call several times a second.
    fn change_count(&mut self) -> Result<u64>;
    /// The clipboard's content, or `None` when it holds nothing Otherdesk
    /// shares (it is empty, or holds virtual files we put there, say).
    fn read(&mut self) -> Result<Option<ClipData>>;
    fn write(&mut self, data: &ClipData) -> Result<()>;
    /// Puts files on the clipboard whose contents are read from `source`
    /// only when (and if) they are pasted.
    fn write_files(&mut self, files: Vec<VirtualFile>, source: Arc<dyn FileSource>) -> Result<()>;
}

/// This computer's clipboard, or `Unsupported` where there is no backend yet.
pub fn system_clipboard() -> Result<Box<dyn Clipboard>> {
    #[cfg(windows)]
    {
        Ok(Box::new(crate::win32::WindowsClipboard::new()?))
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported)
    }
}

/// A clipboard that lives in memory, for tests. Clones share it, so a test
/// can keep one clone and play the user while the code under test has another.
#[derive(Clone, Default)]
pub struct MemoryClipboard(Arc<Mutex<Memory>>);

#[derive(Default)]
struct Memory {
    count: u64,
    data: Option<ClipData>,
    files: Option<(Vec<VirtualFile>, Arc<dyn FileSource>)>,
}

impl MemoryClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// What is on it now, unless it is virtual files.
    pub fn get(&self) -> Option<ClipData> {
        self.lock().data.clone()
    }

    /// The virtual files on it, if that is what it holds.
    pub fn get_files(&self) -> Option<(Vec<VirtualFile>, Arc<dyn FileSource>)> {
        self.lock().files.clone()
    }

    /// Puts something on it, as the user copying would.
    pub fn set(&self, data: ClipData) {
        let mut m = self.lock();
        m.count += 1;
        m.data = Some(data);
        m.files = None;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Clipboard for MemoryClipboard {
    fn change_count(&mut self) -> Result<u64> {
        Ok(self.lock().count)
    }

    fn read(&mut self) -> Result<Option<ClipData>> {
        Ok(self.get())
    }

    fn write(&mut self, data: &ClipData) -> Result<()> {
        self.set(data.clone());
        Ok(())
    }

    fn write_files(&mut self, files: Vec<VirtualFile>, source: Arc<dyn FileSource>) -> Result<()> {
        let mut m = self.lock();
        m.count += 1;
        m.data = None;
        m.files = Some((files, source));
        Ok(())
    }
}

#[allow(dead_code)] // Only the Windows backend reports OS errors so far.
pub(crate) fn os_error(what: &str, e: impl std::fmt::Display) -> PlatformError {
    PlatformError::Os(format!("{what}: {e}"))
}
