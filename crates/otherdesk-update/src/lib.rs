//! Updates for Otherdesk, from its releases on GitHub.
//!
//! The same rules as Broccoli Desktop's updater:
//!
//! 1. GitHub is asked for the newest release when the app starts, every
//!    [`CHECK_EVERY`], [`RETRY_AFTER`] a check that couldn't be made, and
//!    when the person asks.
//! 2. A copy that setup installed (a release build in
//!    `%ProgramFiles%\Otherdesk`) fetches the newer setup by itself, quietly,
//!    into `%LOCALAPPDATA%\Otherdesk\updates`, and checks its size and its
//!    SHA-256 against GitHub's. Then the window offers "Restart to update".
//!    Any other copy (`cargo run`, a copy elsewhere), or a release whose
//!    setup can't be checked, offers "Download" in the browser instead.
//! 3. "Not now" puts a version away until a newer one comes out.
//! 4. "Restart to update" hashes setup again (it sat in a folder the person
//!    can write to) and starts it quietly with `/RELAUNCH=1`. Windows asks
//!    the person to let setup make changes; once they have, the app quits,
//!    and setup starts Otherdesk again when it's done. A setup that is gone
//!    or changed is downloaded again.
//! 5. A paired computer can ask for an update now ([`Updates::update_now`]):
//!    the same download, then setup at once. Where the Otherdesk service
//!    runs, its screen host takes the request instead and updates with
//!    nobody there to answer Windows ([`unattended`]).
//! 6. One update is installed at a time ([`turn`]).

mod download;
mod release;
mod turn;
pub mod unattended;
mod version;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub use download::{MOST_BYTES, download, file_matches, remove_others, setup_arguments, start_setup};
pub use release::{ARCH, REPOSITORY, Release, Setup, latest, latest_url, parse, setup_name};
pub use version::{is_newer, is_plain, parse_version};

/// This build's version.
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// Between two checks. GitHub answers 60 unauthenticated questions an hour
/// from one address, shared by every computer behind it.
pub const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// After a check that couldn't be made (offline, GitHub busy).
pub const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);
/// Where "Not now" is kept, in Otherdesk's folder.
pub const DISMISSED_FILE: &str = "update.json";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Network(String),
    #[error("GitHub's answer couldn't be read")]
    Unreadable,
    #[error("the downloaded setup was refused: {0}")]
    Mismatch(&'static str),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("the downloaded setup is gone, so it is being downloaded again")]
    Gone,
    #[error("setup wasn't allowed to make changes")]
    NotAllowed,
    #[error("another update is already being installed")]
    Busy,
    #[error("setup couldn't be started: {0}")]
    Start(String),
    #[error("this copy of Otherdesk wasn't installed by its setup, so it doesn't update itself")]
    NotInstalled,
    #[error("Otherdesk {0} has no setup for this computer that can be checked")]
    Unverifiable(String),
}

/// Where the newer setup stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Download {
    /// Nothing fetched: nothing newer, or this copy doesn't install itself.
    #[default]
    Idle,
    Downloading {
        received: u64,
        total: u64,
    },
    /// On disk and checked.
    Ready {
        path: PathBuf,
        sha256: String,
    },
    /// Fetching or checking it failed: the browser it is.
    Failed(String),
}

/// What the window shows about updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// Whether this copy installs updates itself.
    pub automatic: bool,
    /// GitHub is being asked.
    pub checking: bool,
    /// Whether a check has been answered since the app started.
    pub checked: bool,
    /// Why the last check couldn't be made.
    pub error: Option<String>,
    /// The newest release, when it is newer than this build.
    pub release: Option<Release>,
    pub download: Download,
    /// The version "Not now" was last pressed for.
    pub dismissed: Option<String>,
}

/// The strip at the top of the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub version: String,
    /// "Restart to update" when true; "Download" (the release page) when not.
    pub ready: bool,
    /// The release page.
    pub page: String,
}

impl State {
    /// The strip, or `None`: nothing newer, put away with "Not now", or
    /// still downloading (quietly; it shows once it's ready).
    pub fn offer(&self) -> Option<Offer> {
        let release = self.release.as_ref()?;
        if let Some(dismissed) = &self.dismissed
            && parse_version(dismissed).is_some()
            && !is_newer(&release.version, dismissed)
        {
            return None;
        }
        let ready = match &self.download {
            Download::Ready { .. } => true,
            Download::Downloading { .. } => return None,
            Download::Idle | Download::Failed(_) => false,
        };
        Some(Offer { version: release.version.clone(), ready, page: release.page.clone() })
    }
}

/// Whether this copy is the one setup installed, and so the one a newer
/// setup replaces: a release build, running from `%ProgramFiles%\Otherdesk`.
pub fn runs_from_installation() -> bool {
    if cfg!(debug_assertions) {
        return false;
    }
    let (Ok(exe), Some(installed)) = (std::env::current_exe(), otherdesk_platform::service::installed_dir()) else {
        return false;
    };
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase(),
        _ => false,
    };
    exe.parent().is_some_and(|dir| same(dir, &installed))
}

/// `%LOCALAPPDATA%\Otherdesk\updates`.
pub fn updates_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("Otherdesk")
        .join("updates")
}

/// The checks running in the background, and what the window can do.
#[derive(Clone)]
pub struct Updates {
    state: Arc<Mutex<State>>,
    /// Held while a setup downloads, so two never write the same file.
    downloading: Arc<Mutex<()>>,
    wake: mpsc::Sender<()>,
    dismissed_file: PathBuf,
    on_change: Arc<dyn Fn(State) + Send + Sync>,
}

impl Updates {
    /// Starts checking, on a thread of its own. `home` is Otherdesk's
    /// folder (where "Not now" is kept); `on_change` hears every new state.
    pub fn start(home: &Path, on_change: impl Fn(State) + Send + Sync + 'static) -> Updates {
        let dismissed_file = home.join(DISMISSED_FILE);
        let state = State {
            automatic: runs_from_installation(),
            dismissed: read_dismissed(&dismissed_file),
            ..State::default()
        };
        let (wake, woken) = mpsc::channel();
        let updates = Updates {
            state: Arc::new(Mutex::new(state)),
            downloading: Arc::default(),
            wake,
            dismissed_file,
            on_change: Arc::new(on_change),
        };
        let worker = updates.clone();
        std::thread::Builder::new()
            .name("updates".into())
            .spawn(move || {
                loop {
                    let wait = if worker.check() { CHECK_EVERY } else { RETRY_AFTER };
                    match woken.recv_timeout(wait) {
                        Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .ok();
        updates.publish();
        updates
    }

    pub fn state(&self) -> State {
        self.lock().clone()
    }

    /// Asks GitHub again now.
    pub fn check_now(&self) {
        let _ = self.wake.send(());
    }

    /// "Not now": the strip stays away until a newer version.
    pub fn dismiss(&self) {
        let version = {
            let mut state = self.lock();
            let Some(release) = &state.release else { return };
            let version = release.version.clone();
            state.dismissed = Some(version.clone());
            version
        };
        let json = serde_json::json!({ "dismissed": version }).to_string();
        let _ = std::fs::create_dir_all(self.dismissed_file.parent().unwrap_or(Path::new(".")));
        let _ = std::fs::write(&self.dismissed_file, json);
        self.publish();
    }

    /// "Restart to update": starts the downloaded setup, and returns once
    /// the person let it make changes. On `Ok` the app quits so setup can
    /// replace it.
    pub fn start_setup(&self) -> Result<(), Error> {
        let turn = turn::UPDATE.take().ok_or(Error::Busy)?;
        self.start_downloaded()?;
        turn.keep();
        Ok(())
    }

    /// [`Updates::start_setup`], for whoever has the turn to update.
    fn start_downloaded(&self) -> Result<(), Error> {
        let Download::Ready { path, sha256 } = self.lock().download.clone() else {
            return Err(Error::Start("there is no downloaded update".into()));
        };
        let started = start_setup(&path, &sha256);
        if let Err(Error::Mismatch(_) | Error::Gone | Error::Io(_)) = &started {
            // Changed, deleted or put in quarantine: downloaded again now.
            self.lock().download = Download::Idle;
            self.publish();
            self.check_now();
        }
        started
    }

    /// A paired computer asked for the newest Otherdesk: asks GitHub now
    /// and answers what it said, `None` when this is the newest. A newer
    /// one is then downloaded (unless it already is) and its setup started,
    /// in the background; `done` hears how starting it went, and on `Ok`
    /// the app quits so setup can replace it, as for "Restart to update".
    /// While another update is being installed that one is the answer, and
    /// `done` hears nothing.
    pub fn update_now(&self, done: impl FnOnce(Result<(), Error>) + Send + 'static) -> Result<Option<Release>, Error> {
        if !self.lock().automatic {
            return Err(Error::NotInstalled);
        }
        let Some(release) = latest()?.filter(|r| is_newer(&r.version, CURRENT)) else { return Ok(None) };
        let (setup, sha256) = release.verifiable_setup().ok_or_else(|| Error::Unverifiable(release.version.clone()))?;
        let (setup, sha256) = (setup.clone(), sha256.to_owned());
        let Some(turn) = turn::UPDATE.take() else { return Ok(Some(release)) };
        let updates = self.clone();
        let newer = release.clone();
        std::thread::Builder::new()
            .name("update-now".into())
            .spawn(move || {
                {
                    let mut state = updates.lock();
                    state.checked = true;
                    state.error = None;
                    if state.release.as_ref().map(|r| &r.version) != Some(&newer.version) {
                        state.download = Download::Idle;
                    }
                    state.release = Some(newer);
                    // Asked for: not put away any more.
                    state.dismissed = None;
                }
                let started = updates.fetch(&setup, &sha256).and_then(|()| updates.start_downloaded());
                if started.is_ok() {
                    turn.keep();
                }
                done(started);
            })
            .map_err(Error::Io)?;
        Ok(Some(release))
    }

    /// Downloads `setup` (unless it already is), the state following along.
    fn fetch(&self, setup: &Setup, sha256: &str) -> Result<(), Error> {
        let _one_at_a_time = self.downloading.lock().unwrap_or_else(|e| e.into_inner());
        let known = self.lock().download.clone();
        if still_ready(&known, sha256) {
            return Ok(());
        }
        self.lock().download = Download::Downloading { received: 0, total: setup.size };
        self.publish();
        let mut shown = 0;
        let outcome = download(setup, sha256, &updates_dir(), &mut |received, total| {
            // A new state for each whole percent, not for each piece.
            let percent = received.saturating_mul(100) / total.max(1);
            if percent != shown {
                shown = percent;
                self.lock().download = Download::Downloading { received, total };
                self.publish();
            }
        });
        let result = match outcome {
            Ok(path) => {
                self.lock().download = Download::Ready { path, sha256: sha256.to_owned() };
                Ok(())
            }
            Err(e) => {
                self.lock().download = Download::Failed(e.to_string());
                Err(e)
            }
        };
        self.publish();
        result
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self) {
        let state = self.state();
        (self.on_change)(state);
    }

    /// One check, and the download it leads to: whether GitHub answered.
    fn check(&self) -> bool {
        self.lock().checking = true;
        self.publish();
        let answer = latest();
        let release = {
            let mut state = self.lock();
            state.checking = false;
            match answer {
                Err(e) => {
                    state.error = Some(e.to_string());
                    drop(state);
                    self.publish();
                    return false;
                }
                Ok(release) => {
                    state.checked = true;
                    state.error = None;
                    let release = release.filter(|r| is_newer(&r.version, CURRENT));
                    if state.release.as_ref().map(|r| &r.version) != release.as_ref().map(|r| &r.version) {
                        state.download = Download::Idle;
                    }
                    state.release = release.clone();
                    (state.automatic, release)
                }
            }
        };
        self.publish();

        let (automatic, release) = release;
        let dir = updates_dir();
        let Some(release) = release else {
            // Nothing newer: the setup this copy came from can go.
            if automatic {
                remove_others(&dir, None);
            }
            return true;
        };
        let Some((setup, sha256)) = release.verifiable_setup().filter(|_| automatic) else { return true };
        // Failing shows in the state.
        let _ = self.fetch(setup, sha256);
        true
    }
}

/// Whether the setup with this hash is downloaded, and still there.
fn still_ready(download: &Download, sha256: &str) -> bool {
    matches!(download, Download::Ready { path, sha256: ready } if ready == sha256 && file_matches(path, sha256))
}

fn read_dismissed(path: &Path) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    json.get("dismissed")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> Release {
        Release { version: version.into(), page: format!("{REPOSITORY}/releases/tag/v{version}"), setup: None }
    }

    fn state(version: &str, download: Download) -> State {
        State { release: Some(release(version)), download, ..State::default() }
    }

    #[test]
    fn nothing_newer_offers_nothing() {
        assert_eq!(State::default().offer(), None);
    }

    #[test]
    fn a_copy_that_cannot_install_itself_offers_the_download() {
        let offer = state("0.2.0", Download::Idle).offer().unwrap();
        assert_eq!((offer.version.as_str(), offer.ready), ("0.2.0", false));
        assert!(!state("0.2.0", Download::Failed("x".into())).offer().unwrap().ready);
    }

    #[test]
    fn the_download_is_quiet_until_it_is_ready() {
        assert_eq!(state("0.2.0", Download::Downloading { received: 1, total: 2 }).offer(), None);
        let ready = Download::Ready { path: "x".into(), sha256: String::new() };
        assert!(state("0.2.0", ready).offer().unwrap().ready);
    }

    #[test]
    fn not_now_lasts_until_a_newer_version() {
        let mut s = state("0.2.0", Download::Idle);
        s.dismissed = Some("0.2.0".into());
        assert_eq!(s.offer(), None);
        s.release = Some(release("0.3.0"));
        assert!(s.offer().is_some());
        s.dismissed = Some("garbage".into());
        assert!(s.offer().is_some());
    }

    #[test]
    fn not_now_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(DISMISSED_FILE);
        std::fs::write(&file, r#"{"dismissed":"0.2.0"}"#).unwrap();
        assert_eq!(read_dismissed(&file).as_deref(), Some("0.2.0"));
        assert_eq!(read_dismissed(&dir.path().join("none.json")), None);
    }

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn a_setup_no_longer_there_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Otherdesk-0.2.0-x64-setup.exe");
        std::fs::write(&path, b"abc").unwrap();
        let ready = Download::Ready { path: path.clone(), sha256: ABC.into() };
        assert!(still_ready(&ready, ABC));
        assert!(!still_ready(&ready, &"0".repeat(64)));
        std::fs::remove_file(&path).unwrap();
        assert!(!still_ready(&ready, ABC));
        assert!(!still_ready(&Download::Idle, ABC));
    }

    #[test]
    fn a_setup_deleted_after_its_download_is_fetched_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Otherdesk-0.2.0-x64-setup.exe");
        let (wake, woken) = mpsc::channel();
        let updates = Updates {
            state: Arc::new(Mutex::new(state("0.2.0", Download::Ready { path, sha256: ABC.into() }))),
            downloading: Arc::default(),
            wake,
            dismissed_file: dir.path().join(DISMISSED_FILE),
            on_change: Arc::new(|_| {}),
        };
        assert!(matches!(updates.start_setup(), Err(Error::Gone)));
        assert_eq!(updates.state().download, Download::Idle);
        woken.try_recv().expect("asked to download it again");
        // The turn was given back: trying again says why it can't.
        assert!(matches!(updates.start_setup(), Err(Error::Start(_))));
    }

    #[test]
    fn a_debug_build_never_installs_itself() {
        if cfg!(debug_assertions) {
            assert!(!runs_from_installation());
        }
    }
}
