//! Otherdesk's engine: who this computer is, encrypted connections to other
//! computers, finding them on the local network, pairing, and sharing the
//! clipboard with paired computers.
//!
//! Start a [`Node`]; it advertises this computer, lists the ones it finds,
//! pairs with them when both people confirm the same code, and keeps paired
//! computers connected.

mod bridge;
mod clipboard;
pub mod discovery;
mod drives;
mod files;
pub mod identity;
mod internet;
pub mod node;
mod outbox;
mod pairing;
mod problem;
mod quality;
mod screen;
pub mod secure;
mod settings;
mod slots;
mod store;
mod wake;

use std::path::PathBuf;

pub use clipboard::{Copied, human_bytes};
pub use drives::DriveState;
pub use identity::{DeviceId, computer_name, default_home};
pub use internet::N0_SERVERS;
pub use node::{
    ClipboardActivity, Computer, DesktopView, Event, InternetStatus, Link, Me, Node, NodeConfig, PeerVersion,
    RemoteUpdate, Snapshot, Status, Updater, Wake,
};
pub use otherdesk_platform::{DesktopId, service, system_screens, virtual_display};
pub use otherdesk_proto::{
    Acceleration, Adaptive, Chroma, Engine, FrameRate, OwnMonitors, PROTOCOL_VERSION, StreamProfile, StreamQuality,
    UpdateReply, VideoCodec, VideoFormat,
};
pub use problem::Problem;
pub use quality::{Latency, Quality, Streaming, megabits, millis};

/// This build's Otherdesk version, which it tells the computers it meets.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub use pairing::PairingCode;
pub use settings::{Settings, StreamSettings};
pub use wake::{Woken, format_mac, wake_paired};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("encryption failed: {0}")]
    Noise(#[from] snow::Error),
    #[error("network discovery failed: {0}")]
    Discovery(#[from] mdns_sd::Error),
    #[error("{0}")]
    Proto(#[from] otherdesk_proto::ProtoError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Platform(#[from] otherdesk_platform::PlatformError),
    #[error("handshake failed: {0}")]
    Handshake(&'static str),
    #[error("that computer had too many pairing attempts: try again in {0} s, or start pairing on it")]
    PairLater(u32),
    #[error("a different computer answered")]
    DifferentComputer,
    #[error("cancelled")]
    Cancelled,
    #[error("{} is damaged; delete it to start over", .0.display())]
    Corrupt(PathBuf),
    #[error("the other computer runs an incompatible Otherdesk (protocol {0})")]
    Version(u16),
    #[error("the other computer sent something unexpected while connecting")]
    Protocol,
    #[error("that computer isn't on the network right now")]
    NotFound,
    #[error("that computer hasn't said how to wake it up yet: connect to it once with this version of Otherdesk")]
    CantWake,
    #[error("its Otherdesk is too old to be updated from another computer: update it there once")]
    TooOldToUpdate,
}
