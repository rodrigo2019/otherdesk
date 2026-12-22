//! Copied files and folders: listing what was copied here, and making the
//! list another computer sent safe to paste.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use otherdesk_platform::VirtualFile;
use otherdesk_proto::FileEntry;

/// Most files and folders one copy may hold, so that the list fits in one
/// message (100 000 entries is around 10 MB).
pub(crate) const MAX_ENTRIES: usize = 100_000;

/// Everything under what was copied, ready to offer.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    pub entries: Vec<FileEntry>,
    /// Where each entry is on this computer, by the same index.
    pub paths: Vec<PathBuf>,
}

impl Listing {
    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }

    /// What to tell other computers, and what to give them for it.
    pub fn offer(self) -> (Vec<FileEntry>, Vec<Offered>) {
        let offered = self.entries.iter().zip(self.paths);
        let offered = offered.map(|(e, path)| Offered { path, dir: e.dir, size: e.size, modified: e.modified });
        let offered = offered.collect();
        (self.entries, offered)
    }
}

/// Lists what was copied, folders before what is in them. Links to folders
/// are left out (they can loop); unreadable entries are skipped.
pub(crate) fn list(roots: &[PathBuf]) -> Result<Listing, String> {
    let mut out = Listing::default();
    for root in roots {
        let name = match root.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            // A whole drive, like `D:\`: name it after the drive.
            None => root.to_string_lossy().trim_end_matches(['\\', '/', ':']).to_owned(),
        };
        add(root, name, &mut out)?;
    }
    Ok(out)
}

fn add(path: &Path, rel: String, out: &mut Listing) -> Result<(), String> {
    if out.entries.len() >= MAX_ENTRIES {
        return Err(format!("more than {MAX_ENTRIES} files and folders"));
    }
    let Ok(meta) = fs::metadata(path) else { return Ok(()) };
    let modified = modified(&meta);
    if meta.is_dir() {
        out.entries.push(FileEntry { path: rel.clone(), dir: true, size: 0, modified });
        out.paths.push(path.to_owned());
        let Ok(children) = fs::read_dir(path) else { return Ok(()) };
        let mut children: Vec<_> = children.flatten().collect();
        children.sort_by_key(|c| c.file_name());
        for child in children {
            let is_dir_link =
                child.file_type().is_ok_and(|t| t.is_symlink()) && fs::metadata(child.path()).is_ok_and(|m| m.is_dir());
            if is_dir_link {
                continue;
            }
            add(&child.path(), format!("{rel}/{}", child.file_name().to_string_lossy()), out)?;
        }
    } else {
        out.entries.push(FileEntry { path: rel, dir: false, size: meta.len(), modified });
        out.paths.push(path.to_owned());
    }
    Ok(())
}

/// A file offered to other computers, as it was when it was copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Offered {
    path: PathBuf,
    dir: bool,
    size: u64,
    modified: Option<u64>,
}

impl Offered {
    /// Where the file is, if it is still what was offered. The other
    /// computer was told its size, and would paste only that much of it.
    pub fn unchanged(self) -> Option<PathBuf> {
        let meta = fs::metadata(&self.path).ok()?;
        let same = !self.dir && !meta.is_dir() && meta.len() == self.size && modified(&meta) == self.modified;
        same.then_some(self.path)
    }
}

/// When a file was last changed, in milliseconds since 1970.
fn modified(meta: &fs::Metadata) -> Option<u64> {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64)
}

/// Turns the list another computer sent into files to paste, renaming what
/// Windows can't store. Anything that would land outside the folder it is
/// pasted in (`..`, absolute paths) gets an empty path, which the clipboard
/// leaves out; it stays in the list so indexes still match the sender's.
pub(crate) fn to_virtual(entries: &[FileEntry]) -> Vec<VirtualFile> {
    entries
        .iter()
        .map(|e| VirtualFile {
            path: safe_path(&e.path).unwrap_or_default(),
            dir: e.dir,
            size: e.size,
            modified: e.modified.map(|ms| UNIX_EPOCH + Duration::from_millis(ms)),
        })
        .collect()
}

fn safe_path(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        let cleaned: String =
            part.chars().map(|c| if c.is_control() || r#"<>:"|?*"#.contains(c) { '_' } else { c }).collect();
        // Windows drops trailing dots and spaces from names.
        let cleaned = cleaned.trim_end_matches(['.', ' ']);
        if cleaned.is_empty() {
            return None;
        }
        parts.push(cleaned.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_come_before_their_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Fotos");
        fs::create_dir_all(root.join("2024")).unwrap();
        fs::write(root.join("2024/praia.jpg"), b"sol").unwrap();
        fs::write(root.join("a.txt"), b"").unwrap();
        fs::write(dir.path().join("solto.txt"), b"12345").unwrap();

        let l = list(&[root, dir.path().join("solto.txt")]).unwrap();
        let paths: Vec<_> = l.entries.iter().map(|e| (e.path.as_str(), e.dir, e.size)).collect();
        assert_eq!(
            paths,
            [
                ("Fotos", true, 0),
                ("Fotos/2024", true, 0),
                ("Fotos/2024/praia.jpg", false, 3),
                ("Fotos/a.txt", false, 0),
                ("solto.txt", false, 5),
            ]
        );
        assert_eq!(l.bytes(), 8);
        assert_eq!(l.paths.len(), l.entries.len());
    }

    #[test]
    fn nothing_lands_outside_the_paste_folder() {
        assert_eq!(safe_path("Fotos/praia.jpg").as_deref(), Some("Fotos/praia.jpg"));
        assert_eq!(safe_path("que?:<isso>.txt").as_deref(), Some("que___isso_.txt"));
        assert_eq!(safe_path("pasta. /x").as_deref(), Some("pasta/x"));
        for bad in ["../evil", "a/../../evil", "/abs", "a//b", ".", "..", "", "...", "\\\\server\\x"] {
            assert_eq!(safe_path(bad), None, "{bad}");
        }
        // A drive letter becomes an ordinary folder name.
        assert_eq!(safe_path("C:\\Windows").as_deref(), Some("C_/Windows"));
    }
}
