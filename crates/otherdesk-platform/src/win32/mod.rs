//! Windows backend.

mod virtual_files;

use std::borrow::Cow;
use std::sync::Arc;

use arboard::{Error as ClipError, ImageData};

use crate::Result;
use crate::clipboard::{ClipData, Clipboard, FileSource, Image, VirtualFile, os_error};

pub(crate) struct WindowsClipboard {
    inner: arboard::Clipboard,
    /// Started the first time virtual files are put on the clipboard.
    ole: Option<virtual_files::OleThread>,
}

impl WindowsClipboard {
    pub fn new() -> Result<Self> {
        Ok(WindowsClipboard {
            inner: arboard::Clipboard::new().map_err(|e| os_error("opening the clipboard", e))?,
            ole: None,
        })
    }
}

impl Clipboard for WindowsClipboard {
    fn change_count(&mut self) -> Result<u64> {
        // Windows counts every change to the clipboard; 0 means we may not
        // look (another desktop session owns it), so nothing changes for us.
        Ok(clipboard_win::raw::seq_num().map_or(0, |n| u64::from(n.get())))
    }

    fn read(&mut self) -> Result<Option<ClipData>> {
        // Files copied in Explorer first: some apps put their names on the
        // clipboard as text too, but the files are what was copied.
        match self.inner.get().file_list() {
            Ok(paths) if !paths.is_empty() => return Ok(Some(ClipData::Files(paths))),
            Ok(_) | Err(ClipError::ContentNotAvailable) => {}
            Err(e) => return Err(os_error("reading files from the clipboard", e)),
        }
        // Then text: copying cells in Excel puts both text and a picture of
        // them on the clipboard, and the text is what people paste.
        match self.inner.get_text() {
            Ok(text) if !text.is_empty() => return Ok(Some(ClipData::Text(text))),
            Ok(_) | Err(ClipError::ContentNotAvailable) => {}
            Err(e) => return Err(os_error("reading text from the clipboard", e)),
        }
        match self.inner.get_image() {
            Ok(img) => {
                let (Ok(width), Ok(height)) = (u32::try_from(img.width), u32::try_from(img.height)) else {
                    return Ok(None);
                };
                Ok(Some(ClipData::Image(Image { width, height, rgba: img.bytes.into_owned() })))
            }
            Err(ClipError::ContentNotAvailable) => Ok(None),
            Err(e) => Err(os_error("reading an image from the clipboard", e)),
        }
    }

    fn write(&mut self, data: &ClipData) -> Result<()> {
        match data {
            ClipData::Text(text) => {
                self.inner.set_text(text.as_str()).map_err(|e| os_error("putting text on the clipboard", e))
            }
            ClipData::Image(img) => self
                .inner
                .set_image(ImageData {
                    width: img.width as usize,
                    height: img.height as usize,
                    bytes: Cow::Borrowed(&img.rgba),
                })
                .map_err(|e| os_error("putting an image on the clipboard", e)),
            ClipData::Files(paths) => {
                self.inner.set().file_list(paths).map_err(|e| os_error("putting files on the clipboard", e))
            }
        }
    }

    fn write_files(&mut self, files: Vec<VirtualFile>, source: Arc<dyn FileSource>) -> Result<()> {
        if self.ole.is_none() {
            self.ole = Some(virtual_files::OleThread::start()?);
        }
        self.ole.as_ref().expect("just started").put_on_clipboard(files, source)
    }
}
