//! Who this computer is: a long-lived key pair whose public half is the
//! device ID other computers pin when they pair with us.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::secure::NOISE_PARAMS;
use crate::{Error, Result};

/// A computer's identity on the network: its 32-byte public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(pub [u8; 32]);

impl DeviceId {
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(DeviceId)
    }

    /// All 64 hex digits, as stored and advertised.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
        }
        Some(DeviceId(out))
    }

    /// The first 8 bytes in four groups, for showing people: `A1B2-C3D4-E5F6-0718`.
    pub fn short(&self) -> String {
        let hex = self.to_hex().to_uppercase();
        [&hex[0..4], &hex[4..8], &hex[8..12], &hex[12..16]].join("-")
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({})", self.short())
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.short())
    }
}

/// This computer's name and key pair.
pub struct Identity {
    pub name: String,
    pub id: DeviceId,
    private_key: Vec<u8>,
}

impl Identity {
    /// Reads the key pair from `home`, creating one the first time.
    pub fn load_or_create(home: &Path, name: String) -> Result<Self> {
        let path = home.join("identity.key");
        let private_key = match std::fs::read_to_string(&path) {
            Ok(hex) => DeviceId::from_hex(hex.trim())
                .ok_or_else(|| Error::Corrupt(path.clone()))?
                .0
                .to_vec(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let keypair = snow::Builder::new(NOISE_PARAMS.parse()?).generate_keypair()?;
                std::fs::create_dir_all(home)?;
                let hex = DeviceId::from_slice(&keypair.private).expect("x25519 keys are 32 bytes").to_hex();
                std::fs::write(&path, hex)?;
                keypair.private
            }
            Err(e) => return Err(e.into()),
        };
        let id = public_key(&private_key)?;
        Ok(Identity { name, id, private_key })
    }

    pub(crate) fn private_key(&self) -> &[u8] {
        &self.private_key
    }
}

fn public_key(private_key: &[u8]) -> Result<DeviceId> {
    use snow::resolvers::{CryptoResolver, DefaultResolver};
    let params: snow::params::NoiseParams = NOISE_PARAMS.parse()?;
    let mut dh = DefaultResolver.resolve_dh(&params.dh).ok_or(Error::Handshake("no x25519"))?;
    dh.set(private_key);
    Ok(DeviceId::from_slice(dh.pubkey()).expect("x25519 keys are 32 bytes"))
}

/// Where Otherdesk keeps its key and paired computers: `OTHERDESK_HOME` if
/// set (handy for running two copies on one machine), else the OS config
/// folder (`%APPDATA%\Otherdesk` on Windows).
pub fn default_home() -> PathBuf {
    if let Some(home) = std::env::var_os("OTHERDESK_HOME") {
        return PathBuf::from(home);
    }
    dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("Otherdesk")
}

/// The computer's name as the OS reports it.
pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Unnamed computer".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_created_once_and_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create(dir.path(), "a".into()).unwrap();
        let b = Identity::load_or_create(dir.path(), "a".into()).unwrap();
        assert_eq!(a.id, b.id);
        let other = tempfile::tempdir().unwrap();
        let c = Identity::load_or_create(other.path(), "c".into()).unwrap();
        assert_ne!(a.id, c.id);
    }

    #[test]
    fn device_ids_round_trip_through_hex() {
        let id = DeviceId([0xab; 32]);
        assert_eq!(DeviceId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(id.short(), "ABAB-ABAB-ABAB-ABAB");
        assert_eq!(DeviceId::from_hex("zz"), None);
    }
}
