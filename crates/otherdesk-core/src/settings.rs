//! What the person chose for this computer, kept in `settings.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use otherdesk_proto::{StreamQuality, VideoCodec};
use serde::{Deserialize, Serialize};

use crate::Result;

/// Settings apply to this computer only: to what it sends and to what it
/// accepts from others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Share copied files and folders, not only text and images.
    pub share_files: bool,
    /// Largest copy of files (all of them together) to send or accept;
    /// `None` for no limit.
    pub max_files_bytes: Option<u64>,
    /// Let paired computers see this one's screen (and, later, use its
    /// mouse and keyboard).
    pub share_screen: bool,
    /// While a paired computer watches, show this screen at the size of
    /// the watcher's (or as close as the graphics card offers, NVIDIA DSR
    /// and AMD VSR offering bigger ones), so the picture arrives 1:1; its
    /// own size comes back when the watcher leaves.
    pub match_watcher_size: bool,
    /// Virtual desktops that show another computer: desktop ID (as the OS
    /// names it) → the computer's device ID, in hex.
    pub desktops: BTreeMap<String, String>,
    /// How other computers' screens are streamed to this one.
    pub stream: StreamSettings,
}

/// How a screen this computer shows is streamed to it: asked of the other
/// computer each time a stream starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamSettings {
    pub quality: StreamQuality,
    /// Pictures on their way at once (1 to 3): 1 shows each picture
    /// soonest, more keep motion smoother on a slow network or decoder.
    pub in_flight: u8,
    /// The codec to ask for; `None` lets Otherdesk choose (H.264, whose
    /// decoder shows each picture as soon as it arrives).
    pub codec: Option<VideoCodec>,
}

impl Default for StreamSettings {
    fn default() -> Self {
        StreamSettings { quality: StreamQuality::Max, in_flight: 2, codec: None }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            share_files: true,
            max_files_bytes: None,
            share_screen: true,
            match_watcher_size: false,
            desktops: BTreeMap::new(),
            stream: StreamSettings::default(),
        }
    }
}

impl Settings {
    /// Why a copy of `bytes` worth of files isn't shared, if it isn't.
    pub(crate) fn refuse_files(&self, bytes: u64) -> Option<String> {
        if !self.share_files {
            return Some("files are turned off".into());
        }
        match self.max_files_bytes {
            Some(max) if bytes > max => Some(format!("larger than the {} limit", crate::human_bytes(max))),
            _ => None,
        }
    }

    pub(crate) fn load(home: &Path) -> Result<Self> {
        let path = file(home);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| crate::Error::Corrupt(path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn save(&self, home: &Path) -> Result<()> {
        std::fs::create_dir_all(home)?;
        let path = file(home);
        // Write then rename, so a crash mid-write can't leave a half file.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

fn file(home: &Path) -> PathBuf {
    home.join("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_kept_and_missing_ones_get_defaults() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(Settings::load(home.path()).unwrap(), Settings::default());
        let s = Settings {
            share_files: false,
            max_files_bytes: Some(1 << 30),
            share_screen: false,
            match_watcher_size: true,
            desktops: [("{D1}".to_owned(), "ab".repeat(32))].into(),
            stream: StreamSettings { quality: StreamQuality::Saver, in_flight: 1, codec: Some(VideoCodec::Av1) },
        };
        s.save(home.path()).unwrap();
        assert_eq!(Settings::load(home.path()).unwrap(), s);
        // A file from an older version, without the newer settings.
        std::fs::write(home.path().join("settings.json"), "{}").unwrap();
        assert_eq!(Settings::load(home.path()).unwrap(), Settings::default());
    }

    #[test]
    fn files_are_refused_when_off_or_too_large() {
        let s = Settings { max_files_bytes: Some(1000), ..Settings::default() };
        assert_eq!(s.refuse_files(1000), None);
        assert!(s.refuse_files(1001).unwrap().contains("limit"));
        let off = Settings { share_files: false, ..Settings::default() };
        assert!(off.refuse_files(0).is_some());
    }
}
