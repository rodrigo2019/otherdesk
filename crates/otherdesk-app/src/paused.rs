//! "Pause sharing": the screen, copied files and this computer's files stop
//! being shared at once, and go back to just what they were.
//!
//! Copied text and images have no setting to turn off, so they keep going
//! to connected computers, and the words say so.
//!
//! What was on is kept in `paused` in Otherdesk's folder for as long as the
//! pause lasts, so a restart neither ends it nor forgets it. It is written
//! before anything is turned off and removed after everything is back on:
//! stopped halfway, the pause holds. What fails is undone, so that the file
//! and the settings say the same; what is shared is only ever read from the
//! settings.

use std::io;
use std::path::{Path, PathBuf};

use otherdesk_core::{Error, Node, Settings};

/// What was shared when it was paused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shared {
    pub screen: bool,
    pub copied_files: bool,
    pub drives: bool,
}

impl Shared {
    fn of(s: &Settings) -> Shared {
        Shared { screen: s.share_screen, copied_files: s.share_files, drives: s.share_drives }
    }

    fn in_settings(self, s: Settings) -> Settings {
        Settings { share_screen: self.screen, share_files: self.copied_files, share_drives: self.drives, ..s }
    }

    fn write(self) -> String {
        [(self.screen, "screen"), (self.copied_files, "copied-files"), (self.drives, "drives")]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, name)| format!("{name}\n"))
            .collect()
    }

    fn read(text: &str) -> Shared {
        let has = |name| text.lines().any(|line| line.trim() == name);
        Shared { screen: has("screen"), copied_files: has("copied-files"), drives: has("drives") }
    }
}

fn file(home: &Path) -> PathBuf {
    home.join("paused")
}

/// What was shared before the pause; `None` when it isn't paused.
pub fn now(home: &Path) -> io::Result<Option<Shared>> {
    match std::fs::read_to_string(file(home)) {
        Ok(text) => Ok(Some(Shared::read(&text))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether anything that a pause turns off is on.
pub fn shares(s: &Settings) -> bool {
    Shared::of(s) != Shared::default()
}

fn keep(home: &Path, before: Shared) -> io::Result<()> {
    // Whole or not at all: half of it would forget what was on.
    let new = home.join("paused.new");
    std::fs::write(&new, before.write())?;
    std::fs::rename(&new, file(home))
}

/// Stops sharing. Already paused, it only makes sure that nothing is on.
pub fn pause(home: &Path, node: &Node) -> Result<Shared, Error> {
    let settings = node.settings();
    let kept = now(home);
    if !shares(&settings) {
        if let Some(before) = kept? {
            return Ok(before);
        }
        keep(home, Shared::default())?;
        return Ok(Shared::default());
    }
    // What is on now was chosen last, whatever an earlier pause left behind.
    let before = Shared::of(&settings);
    keep(home, before)?;
    if let Err(e) = node.set_settings(Shared::default().in_settings(settings)) {
        // It wasn't paused, and isn't now. A pause from before stays, for
        // the next start to hold.
        if let Ok(None) = kept {
            let _ = std::fs::remove_file(file(home));
        }
        return Err(e);
    }
    Ok(before)
}

/// Shares again what was shared before the pause, and nothing else.
pub fn resume(home: &Path, node: &Node) -> Result<(), Error> {
    let Some(before) = now(home)? else { return Ok(()) };
    let settings = node.settings();
    let paused = !shares(&settings);
    if paused {
        node.set_settings(before.in_settings(settings.clone()))?;
    }
    if let Err(e) = std::fs::remove_file(file(home)) {
        // Shared now and paused again by the next start would be neither.
        if paused {
            node.set_settings(settings)?;
        }
        return Err(e.into());
    }
    Ok(())
}

/// What to say when pausing or resuming failed, with what is so now.
pub fn failed(pause: bool, shares: bool, why: &Error) -> String {
    match (pause, shares) {
        (true, true) => format!("Couldn't pause sharing. It is still on: {why}."),
        (true, false) => format!("Couldn't pause sharing, but nothing it would stop is on: {why}."),
        (false, false) => format!("Couldn't resume sharing. It is still paused: {why}."),
        (false, true) => format!("Sharing is on, but may be paused again when Otherdesk restarts: {why}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otherdesk_core::NodeConfig;

    fn node(home: &Path) -> Node {
        let config = NodeConfig {
            name: "PAUSED".into(),
            home: home.to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: None,
            desktops: None,
            mounter: None,
            updater: None,
        };
        Node::start(config, |_| {}).unwrap()
    }

    #[test]
    fn a_pause_outlives_a_restart_and_gives_back_just_what_was_on() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let n = node(home);
        // The drives were off, and stay off.
        let chosen = Settings { share_screen: true, share_files: true, share_drives: false, ..n.settings() };
        n.set_settings(chosen.clone()).unwrap();
        let before = Shared { screen: true, copied_files: true, drives: false };
        assert_eq!(pause(home, &n).unwrap(), before);
        assert_eq!(Shared::of(&n.settings()), Shared::default());
        // Twice changes nothing: what was on isn't forgotten.
        assert_eq!(pause(home, &n).unwrap(), before);
        n.shutdown();

        let n = node(home);
        assert_eq!(now(home).unwrap(), Some(before));
        assert_eq!(Shared::of(&n.settings()), Shared::default());
        // Something else changed meanwhile is kept.
        n.set_settings(Settings { share_sound: !chosen.share_sound, ..n.settings() }).unwrap();
        resume(home, &n).unwrap();
        assert_eq!(n.settings(), Settings { share_sound: !chosen.share_sound, ..chosen });
        assert_eq!(now(home).unwrap(), None);
        // Not paused: nothing to give back.
        resume(home, &n).unwrap();
        n.shutdown();
    }

    #[test]
    fn a_pause_cut_short_still_holds() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let n = node(home);
        let chosen = Settings { share_screen: true, share_files: false, share_drives: false, ..n.settings() };
        n.set_settings(chosen).unwrap();
        // Ended after writing what was on, before turning it off.
        std::fs::write(file(home), "screen\n").unwrap();
        assert_eq!(pause(home, &n).unwrap(), Shared { screen: true, ..Shared::default() });
        assert!(!shares(&n.settings()));
        n.shutdown();
    }

    /// Settings are saved through this name: a folder there stops it.
    fn block_saving(home: &Path, block: bool) {
        let at = home.join("settings.json.tmp");
        if block { std::fs::create_dir(at) } else { std::fs::remove_dir(at) }.unwrap();
    }

    #[test]
    fn a_pause_that_cannot_be_saved_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let n = node(home);
        let chosen = Settings { share_screen: true, share_files: false, share_drives: true, ..n.settings() };
        n.set_settings(chosen.clone()).unwrap();
        block_saving(home, true);
        assert!(pause(home, &n).is_err());
        assert_eq!((n.settings(), now(home).unwrap()), (chosen.clone(), None), "neither says paused");
        // A pause that the last run left is still there for the next start.
        std::fs::write(file(home), "screen\n").unwrap();
        assert!(pause(home, &n).is_err());
        assert!(now(home).unwrap().is_some());
        block_saving(home, false);
        // What is on now counts, not what was on at that earlier pause.
        let before = pause(home, &n).unwrap();
        assert_eq!(before, Shared { screen: true, copied_files: false, drives: true });
        block_saving(home, true);
        assert!(resume(home, &n).is_err());
        assert!(!shares(&n.settings()) && now(home).unwrap() == Some(before), "still paused");
        block_saving(home, false);
        resume(home, &n).unwrap();
        assert_eq!((n.settings(), now(home).unwrap()), (chosen, None));
        n.shutdown();
    }

    #[cfg(windows)]
    #[test]
    fn a_resume_that_cannot_forget_the_pause_stays_paused() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let n = node(home);
        n.set_settings(Settings { share_screen: true, ..n.settings() }).unwrap();
        let before = pause(home, &n).unwrap();
        // Another program reads the file, and lets nobody remove it.
        const SHARE_READ: u32 = 1;
        let reader = std::fs::OpenOptions::new().read(true).share_mode(SHARE_READ).open(file(home)).unwrap();
        assert!(resume(home, &n).is_err());
        assert!(!shares(&n.settings()) && now(home).unwrap() == Some(before));
        drop(reader);
        resume(home, &n).unwrap();
        assert!(shares(&n.settings()) && now(home).unwrap().is_none());
        n.shutdown();
    }
}
