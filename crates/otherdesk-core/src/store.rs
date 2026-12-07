//! The computers this one is paired with, kept in `paired.json`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::identity::DeviceId;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedComputer {
    /// The name it last told us.
    pub name: String,
}

pub(crate) struct PairedStore {
    path: PathBuf,
    /// Keyed by the device ID in hex.
    computers: BTreeMap<String, PairedComputer>,
}

impl PairedStore {
    pub fn load(home: &std::path::Path) -> Result<Self> {
        let path = home.join("paired.json");
        let computers = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| crate::Error::Corrupt(path.clone()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(PairedStore { path, computers })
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

    pub fn insert(&mut self, id: DeviceId, name: String) -> Result<()> {
        let entry = PairedComputer { name };
        if self.computers.get(&id.to_hex()) == Some(&entry) {
            return Ok(());
        }
        self.computers.insert(id.to_hex(), entry);
        self.save()
    }

    pub fn remove(&mut self, id: &DeviceId) -> Result<()> {
        if self.computers.remove(&id.to_hex()).is_some() {
            self.save()?;
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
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
