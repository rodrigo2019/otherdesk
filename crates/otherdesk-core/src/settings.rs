//! What the person chose for this computer, kept in `settings.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use otherdesk_proto::{
    Acceleration, Adaptive, Chroma, FrameRate, OwnMonitors, StreamProfile, StreamQuality, VideoCodec,
};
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
    /// Let the paired computers that see this screen hear this computer's
    /// sound too.
    pub share_sound: bool,
    /// Let paired computers open this one's drives, with the access the
    /// person signed in here has. Off until turned on.
    pub share_drives: bool,
    /// Virtual desktops that show another computer: desktop ID (as the OS
    /// names it) → the computer's device ID, in hex.
    pub desktops: BTreeMap<String, String>,
    /// How other computers' screens are streamed to this one.
    pub stream: StreamSettings,
    /// The server that relays connections to paired computers over the
    /// internet (`https://relay.example.com`), or `n0` for number 0's
    /// public test servers; `None` keeps Otherdesk on the local network.
    pub internet: Option<String>,
}

/// How a screen this computer shows is streamed to it: asked of the other
/// computer each time a stream starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamSettings {
    pub profile: StreamProfile,
    pub fps: FrameRate,
    pub chroma: Chroma,
    pub acceleration: Acceleration,
    pub quality: StreamQuality,
    /// Automatic is Best with live feedback. Preserve existing manual
    /// selections when reading settings written before this option.
    #[serde(default)]
    pub adaptive: Adaptive,
    /// Pictures on their way at once (1 to 3): 1 shows each picture
    /// soonest, more keep motion smoother on a slow network or decoder.
    pub in_flight: u8,
    /// Prefer this codec if both computers can use it.
    pub codec: Option<VideoCodec>,
    /// Ask the other computer to switch its monitor to the display mode
    /// that suits this screen best while it is shown here (and back
    /// after), so its picture fills this screen pixel for pixel.
    pub match_resolution: bool,
    /// Ask the other computer to show itself on a virtual display of this
    /// screen's size and refresh rate instead. Where it can't,
    /// `match_resolution` says what it does.
    pub virtual_display: bool,
    /// What its own monitors do meanwhile.
    pub own_monitors: OwnMonitors,
    /// Play the other computer's sound here, while its screen shows. Not
    /// asked of it at the start only: changing it changes the stream as it
    /// goes.
    pub sound: bool,
    /// Keep how the connection is doing (its delay, Mbit/s and pictures a
    /// second) over a corner of the other computer's screen, not only in
    /// the notch. Changes nothing the other computer is asked.
    pub overlay: bool,
}

impl StreamSettings {
    /// Apply a preset without overwriting explicit codec/display overrides.
    pub fn set_profile(&mut self, profile: StreamProfile) {
        self.profile = profile;
        self.quality = StreamQuality::Max;
        self.adaptive = match profile {
            StreamProfile::Automatic | StreamProfile::Productivity => Adaptive::Detail,
            StreamProfile::Smooth | StreamProfile::Gaming => Adaptive::Motion,
        };
        self.in_flight = if profile == StreamProfile::Gaming { 1 } else { 2 };
    }

    /// Whether a stream asked with `self` must start again to be as `now`
    /// asks: sound changes as it goes, and the overlay is this side's own.
    pub(crate) fn restarts_for(&self, now: &StreamSettings) -> bool {
        StreamSettings { sound: now.sound, overlay: now.overlay, ..*self } != *now
    }
}

impl Default for StreamSettings {
    fn default() -> Self {
        StreamSettings {
            profile: StreamProfile::Automatic,
            fps: FrameRate::Auto,
            chroma: Chroma::Auto,
            acceleration: Acceleration::Auto,
            quality: StreamQuality::Max,
            adaptive: Adaptive::Detail,
            in_flight: 2,
            codec: None,
            match_resolution: true,
            virtual_display: false,
            own_monitors: OwnMonitors::Secondary,
            sound: true,
            overlay: false,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            share_files: true,
            max_files_bytes: None,
            share_screen: true,
            share_sound: true,
            share_drives: false,
            desktops: BTreeMap::new(),
            stream: StreamSettings::default(),
            internet: None,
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
            share_sound: false,
            share_drives: true,
            desktops: [("{D1}".to_owned(), "ab".repeat(32))].into(),
            stream: StreamSettings {
                profile: StreamProfile::Gaming,
                fps: FrameRate::Fps90,
                chroma: Chroma::Subsampled,
                acceleration: Acceleration::Disabled,
                quality: StreamQuality::Saver,
                adaptive: Adaptive::Off,
                in_flight: 1,
                codec: Some(VideoCodec::Av1),
                match_resolution: false,
                virtual_display: true,
                own_monitors: OwnMonitors::Off,
                sound: false,
                overlay: true,
            },
            internet: Some("https://relay.example.com".into()),
        };
        s.save(home.path()).unwrap();
        assert_eq!(Settings::load(home.path()).unwrap(), s);
        // A file from an older version, without the newer settings.
        std::fs::write(home.path().join("settings.json"), "{}").unwrap();
        assert_eq!(Settings::load(home.path()).unwrap(), Settings::default());
    }

    #[test]
    fn existing_stream_choices_stay_manual() {
        let old: StreamSettings = serde_json::from_str(r#"{"quality":"Max","in_flight":1,"overlay":true}"#).unwrap();
        assert_eq!(old.adaptive, Adaptive::Off);
        assert_eq!(old.profile, StreamProfile::Automatic);
        assert_eq!(old.fps, FrameRate::Auto);
        assert_eq!(old.chroma, Chroma::Auto);
        assert_eq!(old.acceleration, Acceleration::Auto);
        assert_eq!(old.in_flight, 1);
        assert!(old.overlay);
        assert_eq!(StreamSettings::default().adaptive, Adaptive::Detail);
        assert!(!StreamSettings::default().overlay);
        // It changes the other computer's monitors: only when chosen.
        assert!(!old.virtual_display && !StreamSettings::default().virtual_display);
        assert_eq!(old.own_monitors, OwnMonitors::Secondary);
    }

    #[test]
    fn video_presets_restart_streams_but_keep_explicit_overrides() {
        let start = StreamSettings {
            codec: Some(VideoCodec::Hevc),
            acceleration: Acceleration::Disabled,
            fps: FrameRate::Fps120,
            chroma: Chroma::Full,
            ..Default::default()
        };
        let mut s = start;
        s.set_profile(StreamProfile::Gaming);
        assert!(start.restarts_for(&s));
        assert_eq!((s.in_flight, s.adaptive), (1, Adaptive::Motion));
        s.set_profile(StreamProfile::Productivity);
        assert_eq!((s.in_flight, s.adaptive), (2, Adaptive::Detail));
        s.set_profile(StreamProfile::Automatic);
        assert_eq!(s, start);
    }

    #[test]
    fn turning_sound_or_the_overlay_on_or_off_keeps_the_stream_going() {
        let s = StreamSettings::default();
        assert!(!s.restarts_for(&StreamSettings { sound: false, ..s }));
        assert!(!s.restarts_for(&StreamSettings { overlay: true, ..s }));
        assert!(s.restarts_for(&StreamSettings { adaptive: Adaptive::Off, overlay: true, ..s }));
        assert!(s.restarts_for(&StreamSettings { quality: StreamQuality::Saver, ..s }));
        assert!(s.restarts_for(&StreamSettings { sound: false, in_flight: 1, ..s }));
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
