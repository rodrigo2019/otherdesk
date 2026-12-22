//! One Otherdesk per data folder.
//!
//! Two copies on the same folder would share an identity and overwrite each
//! other's settings and paired computers. The app and `otherdesk run` both
//! hold a lock on `running.lock` there while they run; Windows lets go of it
//! however the process ends. The Otherdesk service reads the same folder on
//! purpose and doesn't take the lock.
//!
//! `crates/otherdesk` includes this file too.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

/// Held while this copy runs. `None` where the folder can't be locked:
/// starting then says what is wrong with it, if anything is.
#[derive(Debug)]
pub struct HomeLock(#[allow(dead_code)] Option<File>);

/// Another copy of Otherdesk is running on the folder.
#[derive(Debug, PartialEq, Eq)]
pub struct InUse;

pub fn hold(home: &Path) -> Result<HomeLock, InUse> {
    let open = std::fs::create_dir_all(home)
        .and_then(|()| OpenOptions::new().create(true).truncate(false).write(true).open(home.join("running.lock")));
    let Ok(file) = open else { return Ok(HomeLock(None)) };
    match file.try_lock() {
        Ok(()) => Ok(HomeLock(Some(file))),
        Err(TryLockError::WouldBlock) => Err(InUse),
        Err(TryLockError::Error(_)) => Ok(HomeLock(None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_held_by_one_copy_at_a_time() {
        let home = tempfile::tempdir().unwrap();
        let first = hold(home.path()).unwrap();
        assert!(first.0.is_some());
        assert_eq!(hold(home.path()).unwrap_err(), InUse);
        // Another folder is another Otherdesk.
        let other = tempfile::tempdir().unwrap();
        assert!(hold(other.path()).is_ok());
        drop(first);
        assert!(hold(home.path()).is_ok());
    }
}
