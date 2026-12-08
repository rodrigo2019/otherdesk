//! Updating with nobody at the computer: what the Otherdesk service's
//! screen host does when a paired computer asks for the newest Otherdesk.
//!
//! It runs as SYSTEM, so setup needs nobody to let it make changes:
//!
//! 1. GitHub is asked for the newest release, and its setup downloaded
//!    into `%ProgramData%\Otherdesk\updates` and checked, as the app does.
//! 2. The person's Otherdesk, if it runs, is closed (setup replaces it),
//!    and [`RELAUNCH_MARKER`] says so.
//! 3. Setup runs with no window at all. It stops the service (and with it
//!    this screen host), puts the new files in and starts the service
//!    again, for the same person's Otherdesk folder (`/HOME`).
//! 4. The new screen host finds the marker and starts the person's
//!    Otherdesk again, in their session ([`relaunch_app_if_asked`]).

use std::path::{Path, PathBuf};

use crate::download::{download, held_if_unchanged};
use crate::{CURRENT, Error, Release, is_newer, latest, runs_from_installation};

/// In the service's folder: the person's Otherdesk was closed for setup,
/// and is to be started again once the service is back.
pub const RELAUNCH_MARKER: &str = "relaunch-app";
/// The app setup installs next to the service's `otherdesk.exe`.
const APP_EXE: &str = "otherdesk-app.exe";

/// `%ProgramData%\Otherdesk`, where the service keeps its logs.
fn service_dir() -> Option<PathBuf> {
    otherdesk_platform::service::log_dir()
}

/// Asks GitHub for the newest Otherdesk and, when it is newer than this
/// one, answers it and updates to it in the background: downloads its
/// setup and runs it for `home`, the Otherdesk folder the service is for.
/// `None` when this is the newest.
pub fn update(home: &Path) -> Result<Option<Release>, Error> {
    if !runs_from_installation() {
        return Err(Error::NotInstalled);
    }
    let dir = service_dir().ok_or(Error::NotInstalled)?.join("updates");
    let Some(release) = latest()?.filter(|r| is_newer(&r.version, CURRENT)) else { return Ok(None) };
    let (setup, sha256) = release.verifiable_setup().ok_or_else(|| Error::Unverifiable(release.version.clone()))?;
    let (setup, sha256) = (setup.clone(), sha256.to_owned());
    let home = home.to_path_buf();
    let version = release.version.clone();
    std::thread::Builder::new()
        .name("update-unattended".into())
        .spawn(move || {
            eprintln!("updating to Otherdesk {version}, as a paired computer asked");
            let started =
                download(&setup, &sha256, &dir, &mut |_, _| {}).and_then(|path| start_setup(&path, &sha256, &home));
            match started {
                Ok(()) => eprintln!("setup for Otherdesk {version} started"),
                Err(e) => eprintln!("couldn't update to Otherdesk {version}: {e}"),
            }
        })
        .map_err(Error::Io)?;
    Ok(Some(release))
}

/// Setup's command line: no window and no questions (the choices made last
/// time stand), the service kept for `home`, and what it does in `log`.
pub fn setup_arguments(home: &Path, log: &Path) -> String {
    format!("/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /HOME=\"{}\" /LOG=\"{}\"", home.display(), log.display())
}

/// Closes the person's Otherdesk and starts `setup`, if it still hashes
/// to `sha256`.
fn start_setup(setup: &Path, sha256: &str, home: &Path) -> Result<(), Error> {
    let held = held_if_unchanged(setup, sha256)?;
    if close_app()
        && let Some(dir) = service_dir()
    {
        let _ = std::fs::write(dir.join(RELAUNCH_MARKER), CURRENT);
    }
    let log = setup.with_extension("log");
    let started = spawn(setup, &setup_arguments(home, &log));
    drop(held);
    started
}

/// Ends every running Otherdesk app, as uninstalling does: whether one was.
#[cfg(windows)]
fn close_app() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("taskkill")
        .args(["/IM", APP_EXE, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(windows))]
fn close_app() -> bool {
    false
}

/// Starts `exe` with `args`, on its own: it outlives this program, which
/// setup stops.
#[cfg(windows)]
fn spawn(exe: &Path, args: &str) -> Result<(), Error> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(exe)
        .raw_arg(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|e| Error::Start(e.to_string()))
}

#[cfg(not(windows))]
fn spawn(exe: &Path, args: &str) -> Result<(), Error> {
    let _ = (exe, args);
    Err(Error::Start("only on Windows".into()))
}

/// Called as the screen host starts: if an update closed the person's
/// Otherdesk, starts it again for whoever is signed in on the screen,
/// in the tray. Once only.
pub fn relaunch_app_if_asked() {
    let Some(marker) = service_dir().map(|d| d.join(RELAUNCH_MARKER)) else { return };
    if !marker.exists() {
        return;
    }
    let _ = std::fs::remove_file(&marker);
    let Some(app) = otherdesk_platform::service::installed_dir().map(|d| d.join(APP_EXE)) else { return };
    match otherdesk_platform::service::start_for_signed_in_user(&app, "--tray") {
        Ok(()) => eprintln!("started Otherdesk again after updating it"),
        Err(e) => eprintln!("couldn't start Otherdesk again after updating it: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_runs_without_a_window_for_the_same_folder() {
        let args = setup_arguments(
            Path::new(r"C:\Users\A B\AppData\Roaming\Otherdesk"),
            Path::new(r"C:\ProgramData\Otherdesk\updates\x.log"),
        );
        assert_eq!(
            args,
            r#"/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /HOME="C:\Users\A B\AppData\Roaming\Otherdesk" /LOG="C:\ProgramData\Otherdesk\updates\x.log""#
        );
    }

    #[test]
    fn a_debug_build_never_updates_unattended() {
        if cfg!(debug_assertions) {
            assert!(matches!(update(Path::new(".")), Err(Error::NotInstalled)));
        }
    }
}
