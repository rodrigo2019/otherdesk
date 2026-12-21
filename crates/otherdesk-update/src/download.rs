//! Fetching setup and checking it, and handing over to it.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use otherdesk_platform::PlatformError;
use otherdesk_platform::http::{self, Timeouts};
use otherdesk_platform::service;
use sha2::{Digest, Sha256};

use crate::Error;
use crate::release::Setup;

/// Far above any setup Otherdesk has had; a download never goes past it.
pub const MOST_BYTES: u64 = 512 << 20;

/// What every file kept in the updates folder starts with.
const PREFIX: &str = "Otherdesk-";

/// Fetches `setup` into `dir` as `setup.name`, checking its size and its
/// SHA-256 (`sha256`, lowercase hex), and answers where it is. A copy
/// already there that matches is kept; every other `Otherdesk-*` file in
/// `dir` goes. `progress` hears (received, total).
pub fn download(setup: &Setup, sha256: &str, dir: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<PathBuf, Error> {
    let target = dir.join(&setup.name);
    fs::create_dir_all(dir)?;
    remove_others(dir, Some(&setup.name));
    if file_matches(&target, sha256) {
        return Ok(target);
    }

    let total = setup.size.min(MOST_BYTES);
    let mut partial = Partial::create(dir.join(format!("{}.partial", setup.name)))?;
    let mut digest = Sha256::new();
    let mut received = 0u64;
    let mut failure: Option<Error> = None;
    let status = http::get(&setup.url, &[], Timeouts::default(), &mut |piece| {
        received += piece.len() as u64;
        if received > total {
            failure = Some(Error::Mismatch("it is larger than GitHub said"));
            return Err(PlatformError::Os("stopped".into()));
        }
        digest.update(piece);
        if let Err(e) = partial.write(piece) {
            failure = Some(e.into());
            return Err(PlatformError::Os("stopped".into()));
        }
        progress(received, total);
        Ok(())
    });
    if let Some(e) = failure {
        return Err(e);
    }
    match status.map_err(|e| Error::Network(e.to_string()))? {
        200..=299 => {}
        other => return Err(Error::Network(format!("GitHub answered {other}"))),
    }
    if received != setup.size {
        return Err(Error::Mismatch("it is not the size GitHub said"));
    }
    if hex(&digest.finalize()) != sha256 {
        return Err(Error::Mismatch("its SHA-256 isn't the release's"));
    }
    partial.commit(&target)?;
    Ok(target)
}

/// Removes every kept setup, and its log, but `keep`.
pub fn remove_others(dir: &Path, keep: Option<&str>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PREFIX) && Some(name.as_ref()) != keep {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The command line setup gets: its progress shown but no questions (the
/// choices made last time stand), and Otherdesk started again once it's
/// done (`/RELAUNCH=1`, read by `installer\Otherdesk.iss`).
pub fn setup_arguments(log: &Path) -> String {
    format!("/SILENT /SUPPRESSMSGBOXES /NORESTART /SP- /RELAUNCH=1 /LOG=\"{}\"", log.display())
}

/// Starts `setup` if it still hashes to `sha256`: it sat in a folder the
/// person can write to. It's held open, so it can't change, until it has
/// started; Windows asks the person to let it make changes, and this
/// returns once they answered.
pub fn start_setup(setup: &Path, sha256: &str) -> Result<(), Error> {
    let held = held_if_unchanged(setup, sha256)?;
    let log = setup.with_extension("log");
    let _ = fs::remove_file(&log);
    let started = service::start(&held, &setup_arguments(&log)).map_err(|e| match e {
        PlatformError::Os(m) if m == "not allowed" => Error::NotAllowed,
        e => Error::Start(e.to_string()),
    })?;
    until_allowed(|most| started.wait(most), || log.exists())
}

/// How long a setup that began is watched, in case it gives up at once.
const SETTLE: Duration = Duration::from_millis(1500);

/// Waits until setup may make changes. It starts without that right, asks
/// Windows to be started again with it, and ends if the person says no; its
/// log (`began`) appears once it goes ahead. `ended` waits a while for its
/// exit code.
fn until_allowed(mut ended: impl FnMut(Duration) -> Option<u32>, began: impl Fn() -> bool) -> Result<(), Error> {
    let (code, began) = loop {
        if began() {
            break (ended(SETTLE), true);
        }
        if let Some(code) = ended(Duration::from_millis(250)) {
            break (Some(code), began());
        }
    };
    match code {
        None | Some(0) => Ok(()),
        Some(code) if began => Err(Error::Start(format!("setup ended with code {code}"))),
        Some(_) => Err(Error::NotAllowed),
    }
}

/// `setup`, opened so nobody can change it while it is held, once it is
/// known to still hash to `sha256`: it sat in a folder others can write to.
pub(crate) fn held_if_unchanged(setup: &Path, sha256: &str) -> Result<File, Error> {
    let mut file = open_shared_for_reading(setup).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Error::Gone,
        _ => Error::Io(e),
    })?;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match file.read(&mut buf)? {
            0 => break,
            n => digest.update(&buf[..n]),
        }
    }
    if hex(&digest.finalize()) != sha256 {
        return Err(Error::Mismatch("it changed since it was downloaded"));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_shared_for_reading(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_SHARE_READ: others may read it, nobody may write or replace it.
    fs::OpenOptions::new().read(true).share_mode(0x1).open(path)
}

#[cfg(not(windows))]
fn open_shared_for_reading(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// Whether the file at `path` hashes to `sha256`.
pub fn file_matches(path: &Path, sha256: &str) -> bool {
    let Ok(mut file) = File::open(path) else { return false };
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => digest.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    hex(&digest.finalize()) == sha256
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `<name>.partial` while it streams in: removed when dropped, unless
/// renamed onto the target.
struct Partial {
    path: PathBuf,
    file: Option<File>,
}

impl Partial {
    fn create(path: PathBuf) -> io::Result<Self> {
        let file = File::create(&path)?;
        Ok(Partial { path, file: Some(file) })
    }

    fn write(&mut self, piece: &[u8]) -> io::Result<()> {
        self.file.as_mut().ok_or_else(|| io::Error::other("closed"))?.write_all(piece)
    }

    fn commit(mut self, target: &Path) -> io::Result<()> {
        if let Some(file) = self.file.take() {
            file.sync_all()?;
        }
        fs::rename(&self.path, target)?;
        self.path = PathBuf::new();
        Ok(())
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_matches_its_hash_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Otherdesk-0.2.0-x64-setup.exe");
        fs::write(&path, b"abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(file_matches(&path, abc));
        assert!(!file_matches(&path, &"0".repeat(64)));
        assert!(!file_matches(&dir.path().join("missing"), abc));
        assert!(matches!(start_setup(&path, &"0".repeat(64)), Err(Error::Mismatch(_))));
        assert!(matches!(start_setup(&dir.path().join("missing"), abc), Err(Error::Gone)));
    }

    #[test]
    fn the_app_stays_open_unless_setup_goes_ahead() {
        // Asked, and allowed: its log appears while it runs.
        let asked = std::cell::Cell::new(0);
        let wait = |_| {
            asked.set(asked.get() + 1);
            None
        };
        until_allowed(wait, || asked.get() > 3).unwrap();
        // The person said no.
        assert!(matches!(until_allowed(|_| Some(2), || false), Err(Error::NotAllowed)));
        // It began, and gave up.
        assert!(matches!(until_allowed(|_| Some(1), || true), Err(Error::Start(_))));
        // It was done before anyone looked.
        until_allowed(|_| Some(0), || true).unwrap();
    }

    #[test]
    fn only_otherdesk_files_but_the_kept_one_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        for name in
            ["Otherdesk-0.1.0-x64-setup.exe", "Otherdesk-0.2.0-x64-setup.exe", "Otherdesk-0.1.0.log", "mine.txt"]
        {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        remove_others(dir.path(), Some("Otherdesk-0.2.0-x64-setup.exe"));
        let mut left: Vec<String> =
            fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["Otherdesk-0.2.0-x64-setup.exe", "mine.txt"]);
    }

    #[test]
    fn setup_is_quiet_and_starts_otherdesk_again() {
        let args = setup_arguments(Path::new(r"C:\Users\A B\AppData\Local\Otherdesk\updates\x.log"));
        assert_eq!(
            args,
            r#"/SILENT /SUPPRESSMSGBOXES /NORESTART /SP- /RELAUNCH=1 /LOG="C:\Users\A B\AppData\Local\Otherdesk\updates\x.log""#
        );
    }
}
