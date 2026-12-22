//! The computers this one is paired with, kept in `paired.json`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

use otherdesk_proto::InternetAddr;
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::identity::DeviceId;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedComputer {
    /// The name it last told us.
    pub name: String,
    /// Where it listened when last connected, latest first: where to dial
    /// it again when discovery doesn't see it, where to find its screen host
    /// while it isn't connected (locked out, or nobody signed in), and where
    /// to send Wake-on-LAN packets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addrs: Vec<SocketAddr>,
    /// Its network adapters' hardware addresses, to wake it up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub macs: Vec<[u8; 6]>,
    /// How to reach it over the internet, as it last told us.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internet: Option<InternetAddr>,
}

/// Addresses kept for each computer.
const ADDRS_KEPT: usize = 4;

pub(crate) struct PairedStore {
    path: PathBuf,
    /// Keyed by the device ID in hex.
    computers: BTreeMap<String, PairedComputer>,
    /// What is kept here isn't what the file says: saving it failed.
    unsaved: bool,
}

impl PairedStore {
    pub fn load(home: &std::path::Path) -> Result<Self> {
        let path = home.join("paired.json");
        let computers = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| crate::Error::Corrupt(path.clone()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(PairedStore { path, computers, unsaved: false })
    }

    pub fn get(&self, id: &DeviceId) -> Option<&PairedComputer> {
        self.computers.get(&id.to_hex())
    }

    pub fn contains(&self, id: &DeviceId) -> bool {
        self.get(id).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = (DeviceId, &PairedComputer)> {
        self.computers.iter().filter_map(|(hex, c)| Some((DeviceId::from_hex(hex)?, c)))
    }

    /// Adds a computer, or renames one, keeping what else it knows of it.
    pub fn insert(&mut self, id: DeviceId, name: String) -> Result<()> {
        let entry = self.computers.entry(id.to_hex()).or_insert_with(|| PairedComputer {
            name: String::new(),
            addrs: Vec::new(),
            macs: Vec::new(),
            internet: None,
        });
        if entry.name == name {
            return Ok(());
        }
        entry.name = name;
        self.save()
    }

    /// Notes where a paired computer listens now.
    pub fn remember_addr(&mut self, id: &DeviceId, addr: SocketAddr) -> Result<()> {
        let Some(entry) = self.computers.get_mut(&id.to_hex()) else { return Ok(()) };
        if entry.addrs.first() == Some(&addr) {
            return Ok(());
        }
        entry.addrs.retain(|a| *a != addr);
        entry.addrs.insert(0, addr);
        entry.addrs.truncate(ADDRS_KEPT);
        self.save()
    }

    /// Has a paired computer listen at `addrs` before, and nowhere else.
    #[cfg(test)]
    pub fn set_addrs(&mut self, id: &DeviceId, addrs: Vec<SocketAddr>) -> Result<()> {
        let Some(entry) = self.computers.get_mut(&id.to_hex()) else { return Ok(()) };
        entry.addrs = addrs;
        self.save()
    }

    /// Notes a paired computer's hardware addresses.
    pub fn set_macs(&mut self, id: &DeviceId, macs: Vec<[u8; 6]>) -> Result<()> {
        let Some(entry) = self.computers.get_mut(&id.to_hex()) else { return Ok(()) };
        if entry.macs == macs {
            return Ok(());
        }
        entry.macs = macs;
        self.save()
    }

    /// Notes how to reach a paired computer over the internet.
    pub fn set_internet(&mut self, id: &DeviceId, internet: Option<InternetAddr>) -> Result<()> {
        let Some(entry) = self.computers.get_mut(&id.to_hex()) else { return Ok(()) };
        if entry.internet == internet {
            return Ok(());
        }
        entry.internet = internet;
        self.save()
    }

    /// Forgets a paired computer. It is forgotten here even when that can't
    /// be saved.
    pub fn remove(&mut self, id: &DeviceId) -> Result<()> {
        if self.computers.remove(&id.to_hex()).is_some() {
            self.save()?;
        }
        Ok(())
    }

    /// Whether all of it is saved, after trying again what wasn't.
    pub fn save_again(&mut self) -> bool {
        !self.unsaved || self.save().is_ok()
    }

    fn save(&mut self) -> Result<()> {
        let saved = self.write();
        self.unsaved = saved.is_err();
        saved
    }

    fn write(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Write then rename, so a crash mid-write can't leave a half file.
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&self.computers)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_could_not_be_saved_is_saved_later() {
        let home = tempfile::tempdir().unwrap();
        let mut store = PairedStore::load(home.path()).unwrap();
        let id = DeviceId([7; 32]);
        store.insert(id, "desk".into()).unwrap();
        assert!(store.save_again());

        // A folder where the file is written first: saving fails.
        let blocked = home.path().join("paired.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(store.remove(&id).is_err());
        assert!(!store.contains(&id), "forgotten all the same");
        assert!(!store.save_again());
        assert!(PairedStore::load(home.path()).unwrap().contains(&id));

        std::fs::remove_dir(&blocked).unwrap();
        assert!(store.save_again());
        assert!(!PairedStore::load(home.path()).unwrap().contains(&id));
    }
}
