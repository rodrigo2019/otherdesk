//! OS integration for Otherdesk.
//!
//! These traits are what the rest of Otherdesk needs from the operating
//! system. Each OS gets a backend that implements them; so far only the
//! clipboard, on Windows (see the roadmap in the README).

// Unsafe code only where COM requires it (Windows virtual files).
#![deny(unsafe_code)]

mod clipboard;
mod desktops;
mod drives;
pub mod http;
mod input;
mod lossless;
mod net;
pub mod proxy;
mod screen;
pub mod scroll;
pub mod service;
mod sound;
pub mod virtual_display;
#[cfg(windows)]
mod win32;

pub use clipboard::{ClipData, Clipboard, FileSource, FilesPut, Image, MemoryClipboard, VirtualFile, system_clipboard};
pub use desktops::{Desktop, DesktopEditor, DesktopId, Desktops, MemoryDesktops, system_desktops};
pub use drives::{
    DriveMounter, DriveSource, MountedDrive, can_delete, disk_space, drive_label, drive_letters, file_id,
    set_attributes, shown_computers_folder, shows_other_computer, system_drive_mounter,
};
pub use input::{Held, InputEvent, InputInjector, InputSink, MouseButton, Shortcut};
pub use lossless::{LosslessDecoder, LosslessEncoder};
pub use net::mac_addresses;
pub use screen::{
    Acceleration, Capture, Decoder, Decoding, Encoder, Engine, Frame, HeldDisplay, MemoryScreens, MemoryViewer,
    Monitor, OwnMonitors, PickSink, PinSink, PointerShape, PointerTrail, Rate, ScreenArea, Screens, Side, Signal,
    SoundSink, ThumbnailSink, VideoCodec, VideoFormat, VideoFrame, VideoOptions, Viewer, bgra_to_nv12,
    bgra_to_nv12_pair, crossing, enlarge_to_fit, fit, nv12_pair_to_bgra, nv12_to_bgra, resize, system_screens,
    video_size,
};
pub use sound::{
    SOUND_CHANNELS, SOUND_FRAME, SOUND_RATE, SoundCapture, SoundDecoder, SoundEncoder, SoundPlayer, SoundQueue,
    sound_samples,
};
#[cfg(windows)]
pub use win32::pacing::FrameTimer;

pub type Result<T> = std::result::Result<T, PlatformError>;

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("not supported on this platform yet")]
    Unsupported,
    #[error("{0}")]
    Os(String),
    /// Needs a program that isn't installed (its name).
    #[error("{0} isn't installed")]
    NotInstalled(&'static str),
}
