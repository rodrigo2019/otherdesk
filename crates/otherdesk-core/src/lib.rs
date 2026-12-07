//! Otherdesk's engine: who this computer is, encrypted connections to other
//! computers, finding them on the local network, and pairing.
//!
//! Start a [`Node`]; it advertises this computer, lists the ones it finds,
//! pairs with them when both people confirm the same code, and keeps paired
//! computers connected.

pub mod discovery;
pub mod identity;
pub mod node;
pub mod secure;
mod store;

use std::path::PathBuf;

pub use identity::{DeviceId, computer_name, default_home};
pub use node::{Computer, Event, Me, Node, NodeConfig, Snapshot, Status};
pub use secure::PairingCode;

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
    #[error("handshake failed: {0}")]
    Handshake(&'static str),
    #[error("{} is damaged; delete it to start over", .0.display())]
    Corrupt(PathBuf),
    #[error("the other computer runs an incompatible Otherdesk (protocol {0})")]
    Version(u16),
    #[error("the other computer sent something unexpected while connecting")]
    Protocol,
    #[error("that computer isn't on the network right now")]
    NotFound,
}
