//! Copied files and folders: listing what was copied here, and making the
//! list another computer sent safe to paste.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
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
        let mut children = whole(children)?;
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

/// Everything `found` in a folder, or an error: a part would be pasted as if
/// it were the whole.
fn whole<T>(found: impl Iterator<Item = io::Result<T>>) -> Result<Vec<T>, String> {
    found.collect::<io::Result<_>>().map_err(|e| format!("a folder in it could only be read in part: {e}"))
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
    /// Opens the file, if it is still what was offered. The other computer
    /// was told its size, and would paste only that much of it.
    pub fn open(&self) -> Result<File, String> {
        let file = File::open(&self.path).map_err(|e| e.to_string())?;
        if !self.is_still(&file).map_err(|e| e.to_string())? {
            return Err("it may have changed since it was copied: copy it again".into());
        }
        Ok(file)
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    fn is_still(&self, file: &File) -> io::Result<bool> {
        let meta = file.metadata()?;
        Ok(!self.dir && !meta.is_dir() && meta.len() == self.size && modified(&meta) == self.modified)
    }
}

/// Sends what is in `file` from `offset` on to `to`, up to the size it has
/// as `offered`. Not the last of it when the file changed meanwhile: what
/// was sent may then be part of one and part of the other, and only sending
/// less than promised tells the other computer. Nor anything more once it is
/// no longer `allowed`.
pub(crate) fn send(
    file: &mut File,
    offered: &Offered,
    offset: u64,
    to: &mut impl Write,
    allowed: impl Fn() -> bool,
) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    let mut file = file.take(offered.size.saturating_sub(offset));
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                if !allowed() {
                    return Err(io::Error::other("files are no longer shared with that computer"));
                }
                if file.limit() == 0 && !offered.is_still(file.get_ref())? {
                    return Err(io::Error::other("the file changed while it was sent"));
                }
                to.write_all(&buf[..n])?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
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
    fn a_folder_that_stops_half_way_is_not_offered() {
        assert_eq!(whole([Ok(1), Ok(2)].into_iter()), Ok(vec![1, 2]));
        assert!(whole([Ok(1), Err(io::Error::other("the disk went away"))].into_iter()).is_err());
    }

    /// Someone who changes the file, once, while it is being sent.
    struct Meanwhile<'a>(Option<&'a dyn Fn()>, Vec<u8>);

    impl Write for Meanwhile<'_> {
        fn write(&mut self, sent: &[u8]) -> io::Result<usize> {
            self.1.extend(sent);
            if let Some(change) = self.0.take() {
                change();
            }
            Ok(sent.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_file_changed_while_it_is_sent_does_not_arrive_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        fs::write(&path, vec![1u8; 3 << 20]).unwrap();
        let offered = || list(std::slice::from_ref(&path)).unwrap().offer().1.remove(0);
        let sent = |offered: &Offered, change: Option<&dyn Fn()>, offset| {
            let mut to = Meanwhile(change, Vec::new());
            let _ = send(&mut File::open(&path).unwrap(), offered, offset, &mut to, || true);
            to.1.len()
        };
        let as_it_was = offered();
        assert_eq!(sent(&as_it_was, None, 0), 3 << 20);
        assert_eq!(sent(&as_it_was, None, 10), (3 << 20) - 10, "the rest of it");
        assert_eq!(sent(&as_it_was, None, 3 << 20), 0);

        // The same size, but not what it was.
        std::thread::sleep(Duration::from_millis(20));
        let rewrite = || fs::write(&path, vec![2u8; 3 << 20]).unwrap();
        assert!(sent(&as_it_was, Some(&rewrite), 0) < 3 << 20, "part of one and part of the other");
        let as_it_is = offered();
        assert_eq!(sent(&as_it_is, None, 0), 3 << 20);
        let grow = || fs::write(&path, vec![2u8; 4 << 20]).unwrap();
        assert!(sent(&as_it_is, Some(&grow), 0) < 3 << 20);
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
