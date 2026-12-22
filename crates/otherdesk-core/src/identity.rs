//! Who this computer is: a long-lived key pair whose public half is the
//! device ID other computers pin when they pair with us.

use std::fmt;
use std::io::Write;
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
            Ok(hex) => DeviceId::from_hex(hex.trim()).ok_or_else(|| Error::Corrupt(path.clone()))?.0.to_vec(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let keypair = snow::Builder::new(NOISE_PARAMS.parse()?).generate_keypair()?;
                std::fs::create_dir_all(home)?;
                let hex = DeviceId::from_slice(&keypair.private).expect("x25519 keys are 32 bytes").to_hex();
                write_key(&path, &hex)?;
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

    /// The secret only this computer and `other` can work out, each from
    /// its own private key and the other's ID (X25519). Two paired
    /// computers have it without ever having said anything to each other
    /// about it. `None` for an ID that isn't a real key.
    pub(crate) fn shared_secret(&self, other: &DeviceId) -> Option<[u8; 32]> {
        use snow::resolvers::{CryptoResolver, DefaultResolver};
        let params: snow::params::NoiseParams = NOISE_PARAMS.parse().ok()?;
        let mut dh = DefaultResolver.resolve_dh(&params.dh)?;
        dh.set(&self.private_key);
        let mut shared = [0u8; 32];
        dh.dh(&other.0, &mut shared).ok()?;
        // Some IDs give zeros with any key: nothing secret about that.
        (shared != [0u8; 32]).then_some(shared)
    }
}

/// Writes the key's file whole or not at all: written aside, put on the
/// disk, then renamed. Half a key would mean a new identity, and pairing
/// with every computer again.
fn write_key(path: &Path, hex: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("key.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(hex.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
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
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "Unnamed computer".into())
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
    fn the_key_is_written_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        // What a crash while writing it left behind.
        std::fs::write(dir.path().join("identity.key.tmp"), "ab").unwrap();
        let a = Identity::load_or_create(dir.path(), "a".into()).unwrap();
        assert_eq!(Identity::load_or_create(dir.path(), "a".into()).unwrap().id, a.id);
        assert!(!dir.path().join("identity.key.tmp").exists());

        // Where it can't be written, there is no half a key either.
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(other.path().join("identity.key.tmp")).unwrap();
        assert!(Identity::load_or_create(other.path(), "b".into()).is_err());
        assert!(!other.path().join("identity.key").exists());
    }

    #[test]
    fn two_computers_work_out_the_same_secret_and_no_third_does() {
        let homes: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let [a, b, c] = [0, 1, 2].map(|i| Identity::load_or_create(homes[i].path(), "x".into()).unwrap());
        let ab = a.shared_secret(&b.id).unwrap();
        assert_eq!(ab, b.shared_secret(&a.id).unwrap());
        assert_ne!(ab, c.shared_secret(&a.id).unwrap());
        assert_ne!(ab, c.shared_secret(&b.id).unwrap());
        // An ID that is no key: anyone gets zeros from it.
        assert_eq!(a.shared_secret(&DeviceId([0; 32])), None);
    }

    #[test]
    fn device_ids_round_trip_through_hex() {
        let id = DeviceId([0xab; 32]);
        assert_eq!(DeviceId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(id.short(), "ABAB-ABAB-ABAB-ABAB");
        assert_eq!(DeviceId::from_hex("zz"), None);
    }
}
