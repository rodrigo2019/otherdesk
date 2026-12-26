//! Windows backend.

pub(crate) mod capture;
pub(crate) mod codec;
#[cfg(test)]
mod codec_bench;
pub(crate) mod desktops;
mod game;
pub(crate) mod http;
pub(crate) mod input;
pub(crate) mod keymap;
pub(crate) mod net;
pub(crate) mod notch;
pub(crate) mod pacing;
pub(crate) mod proxy;
pub(crate) mod service;
pub(crate) mod session;
pub(crate) mod shell;
mod sidebar;
mod sound;
pub(crate) mod stats;
pub(crate) mod viewer;
pub(crate) mod virtual_display;
mod virtual_files;
mod window_mover;
pub(crate) mod winfsp;

use std::borrow::Cow;
use std::sync::Arc;

use arboard::{Error as ClipError, ImageData};

use crate::Result;
use crate::clipboard::{ClipData, Clipboard, FileSource, FilesPut, Image, VirtualFile, os_error};
use crate::desktops::DesktopId;
use crate::screen::{
    Acceleration, Capture, Decoder, Encoder, HeldDisplay, OwnMonitors, Screens, VideoCodec, VideoFormat, VideoOptions,
    Viewer,
};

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

/// Windows counts every change to the clipboard; 0 means we may not look
/// (another desktop session owns it), so nothing changes for us.
fn change_count() -> u64 {
    clipboard_win::raw::seq_num().map_or(0, |n| u64::from(n.get()))
}

impl Clipboard for WindowsClipboard {
    fn change_count(&mut self) -> Result<u64> {
        Ok(change_count())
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

    fn write_files(&mut self, files: Vec<VirtualFile>, source: Arc<dyn FileSource>) -> Result<FilesPut> {
        if self.ole.is_none() {
            self.ole = Some(virtual_files::OleThread::start()?);
        }
        self.ole.as_ref().expect("just started").put_on_clipboard(files, source)
    }
}

pub(crate) struct WindowsScreens;

impl Screens for WindowsScreens {
    fn capture(&self, monitor: Option<usize>) -> Result<Box<dyn Capture>> {
        Ok(Box::new(capture::DesktopCapture::new(monitor)?))
    }

    fn encoder(&self, width: u32, height: u32, options: &VideoOptions) -> Result<Box<dyn Encoder>> {
        if options.format.codec == VideoCodec::Lossless {
            return Ok(Box::new(crate::LosslessEncoder::new(width, height)));
        }
        Ok(Box::new(codec::MfVideoEncoder::new(width, height, options)?))
    }

    fn decoder(&self, format: VideoFormat) -> Result<Box<dyn Decoder>> {
        if format.codec == VideoCodec::Lossless {
            return Ok(Box::new(crate::LosslessDecoder::new()));
        }
        Ok(Box::new(codec::MfVideoDecoder::new(format)?))
    }

    fn encoder_with(
        &self,
        width: u32,
        height: u32,
        options: &VideoOptions,
        acceleration: Acceleration,
        fps: u32,
    ) -> Result<Box<dyn Encoder>> {
        if options.format.codec == VideoCodec::Lossless {
            return self.encoder(width, height, options);
        }
        Ok(Box::new(codec::MfVideoEncoder::with(width, height, options, acceleration, fps)?))
    }

    fn decoder_with(&self, format: VideoFormat, acceleration: Acceleration) -> Result<Box<dyn Decoder>> {
        if format.codec == VideoCodec::Lossless {
            return self.decoder(format);
        }
        Ok(Box::new(codec::MfVideoDecoder::with(format, acceleration)?))
    }

    fn decoders(&self) -> Vec<VideoCodec> {
        let mut codecs = codec::decoders();
        codecs.push(VideoCodec::Lossless);
        codecs
    }

    fn viewer(&self, title: &str, desktop: Option<&DesktopId>) -> Result<Arc<dyn Viewer>> {
        Ok(Arc::new(viewer::WindowViewer::open(title, desktop)?))
    }

    fn injector(&self) -> Result<Box<dyn crate::input::InputInjector>> {
        Ok(Box::new(input::SendInputInjector::default()))
    }

    fn virtual_display(&self, (width, height): (u32, u32), hz: u32, own: OwnMonitors) -> Result<Box<dyn HeldDisplay>> {
        // Video needs even sides.
        let mode = virtual_display::Mode { width: width & !1, height: height & !1, hz: hz.clamp(24, 240) };
        Ok(Box::new(virtual_display::hold(mode, own)?))
    }

    fn own_monitors(&self) -> bool {
        virtual_display::let_go()
    }

    fn thumbnails(&self, most: (u32, u32)) -> Result<Vec<crate::screen::Frame>> {
        capture::thumbnails(most)
    }

    fn sound(&self) -> Result<Box<dyn crate::SoundCapture>> {
        Ok(Box::new(sound::Loopback::new()?))
    }

    fn speakers(&self) -> Result<Box<dyn crate::SoundPlayer>> {
        Ok(Box::new(sound::Speakers::new()?))
    }
}
