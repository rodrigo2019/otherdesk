//! Keeping this computer's clipboard in step with paired computers': noticing
//! what the user copies here, and putting what was copied there on ours.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use otherdesk_platform::{ClipData, Clipboard, FileSource, Image};
use otherdesk_proto::ClipboardContent;

use crate::files::{self, Offered};
use crate::settings::Settings;

/// What was copied, described for people.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copied {
    Text {
        chars: usize,
    },
    Image {
        width: u32,
        height: u32,
    },
    /// Files and folders: how many files in all, and their total size.
    Files {
        files: usize,
        bytes: u64,
    },
}

impl std::fmt::Display for Copied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Copied::Text { chars: 1 } => write!(f, "1 character of text"),
            Copied::Text { chars } => write!(f, "{chars} characters of text"),
            Copied::Image { width, height } => write!(f, "a {width}×{height} image"),
            Copied::Files { files: 1, bytes } => write!(f, "1 file ({})", human_bytes(bytes)),
            Copied::Files { files, bytes } => write!(f, "{files} files ({})", human_bytes(bytes)),
        }
    }
}

impl Copied {
    pub(crate) fn of(content: &ClipboardContent) -> Copied {
        match content {
            ClipboardContent::Text(t) => Copied::Text { chars: t.chars().count() },
            ClipboardContent::Image { width, height, .. } => Copied::Image { width: *width, height: *height },
            ClipboardContent::Files { entries, .. } => Copied::Files {
                files: entries.iter().filter(|e| !e.dir).count(),
                bytes: entries.iter().map(|e| e.size).sum(),
            },
        }
    }
}

/// "4.3 GB", "120 KB": sizes as Windows shows them.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} bytes"),
        _ if size < 10.0 => format!("{size:.1} {}", UNITS[unit]),
        _ => format!("{size:.0} {}", UNITS[unit]),
    }
}

/// How many offers of copied files stay valid: pasting the files copied
/// a moment ago keeps working after copying something else.
const KEEP_OFFERS: usize = 8;

/// How long to wait for another computer's files to get on the clipboard.
/// They still do later, when something keeps it busy.
const PUT_FILES: Duration = Duration::from_secs(2);

/// Largest image we decode from another computer: 32768×32768 would be 4 GiB.
const MAX_IMAGE_BYTES: usize = 512 * 1024 * 1024;

/// What came of a new copy.
#[derive(Debug, PartialEq)]
pub(crate) enum Polled {
    Share(ClipboardContent),
    /// Not shared, and why (too large, say).
    Refused {
        what: Copied,
        why: String,
    },
}

pub(crate) struct SharedClipboard {
    board: Mutex<Board>,
    /// Files copied here that other computers may fetch, newest last.
    offers: Mutex<VecDeque<(u64, Vec<Offered>)>>,
    next_offer: AtomicU64,
}

struct Board {
    clipboard: Box<dyn Clipboard>,
    /// The change count when we last looked.
    seen: u64,
    /// Hash of what we last sent or received, so the same content isn't
    /// sent again (or back) when an app puts it on the clipboard once more.
    /// Not for files: the same ones may hold something else by now, and what
    /// others were told of them (their sizes) with it.
    last: Option<u64>,
}

impl SharedClipboard {
    pub fn new(mut clipboard: Box<dyn Clipboard>) -> Self {
        // Whatever is on the clipboard already was copied before we started:
        // only what is copied from now on is shared.
        let seen = clipboard.change_count().unwrap_or(0);
        // Offer numbers start somewhere new each run, so another computer
        // can't fetch a file from an earlier run's offer by mistake.
        let start =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) << 16;
        SharedClipboard {
            board: Mutex::new(Board { clipboard, seen, last: None }),
            offers: Mutex::new(VecDeque::new()),
            next_offer: AtomicU64::new(start),
        }
    }

    /// Called a few times a second. Returns what the user copied since the
    /// last call, if anything new; with `share` false, only notes that it
    /// was seen (nobody is connected to send it to).
    pub fn poll(&self, share: bool, settings: &Settings) -> Option<Polled> {
        let mut b = self.lock();
        let count = b.clipboard.change_count().ok()?;
        if count == b.seen {
            return None;
        }
        if !share {
            b.seen = count;
            return None;
        }
        // On an error (another app has the clipboard open) leave `seen` as is
        // and try again next time.
        let data = b.clipboard.read().ok()?;
        b.seen = count;
        let data = data?;
        if matches!(data, ClipData::Files(_)) && !settings.share_files {
            return None;
        }
        let hash = (!matches!(data, ClipData::Files(_))).then(|| hash_of(&data));
        if hash.is_some() && b.last == hash {
            return None;
        }
        b.last = hash;
        drop(b);
        match self.to_content(data, settings) {
            Ok(polled) => Some(polled),
            Err(e) => {
                eprintln!("otherdesk: could not prepare the clipboard to share: {e}");
                None
            }
        }
    }

    /// Puts what another computer copied on this one's clipboard. Files
    /// are read from `source(offer)` when they are pasted.
    pub fn apply(
        &self,
        content: ClipboardContent,
        source: impl FnOnce(u64) -> Arc<dyn FileSource>,
    ) -> Result<(), String> {
        // Our own write changes the count; don't take it for the user copying.
        if let ClipboardContent::Files { offer, entries } = content {
            let files = files::to_virtual(&entries);
            let put = {
                let mut b = self.lock();
                let put = b.clipboard.write_files(files, source(offer)).map_err(|e| e.to_string())?;
                b.last = None;
                put
            };
            // Not with the clipboard locked: that would keep what is copied
            // here, and on other computers, from being shared meanwhile.
            if let Some(put) = put.wait(PUT_FILES) {
                let count = put.map_err(|e| e.to_string())?;
                let mut b = self.lock();
                b.seen = b.seen.max(count);
            }
            return Ok(());
        }
        let data = from_content(content)?;
        let mut b = self.lock();
        b.clipboard.write(&data).map_err(|e| e.to_string())?;
        if let Ok(count) = b.clipboard.change_count() {
            b.seen = count;
        }
        b.last = Some(hash_of(&data));
        Ok(())
    }

    /// File `index` of an offer, if it is still offered and still what it
    /// was when it was copied.
    pub fn offered(&self, offer: u64, index: u32) -> Option<PathBuf> {
        let file = {
            let offers = self.offers.lock().unwrap_or_else(|e| e.into_inner());
            let (_, files) = offers.iter().find(|(id, _)| *id == offer)?;
            files.get(index as usize)?.clone()
        };
        file.unchanged()
    }

    #[cfg(test)]
    pub fn latest_offer(&self) -> Option<u64> {
        self.offers.lock().unwrap().back().map(|(id, _)| *id)
    }

    fn to_content(&self, data: ClipData, settings: &Settings) -> Result<Polled, String> {
        match data {
            ClipData::Text(t) => Ok(Polled::Share(ClipboardContent::Text(t))),
            ClipData::Image(img) => {
                let png = encode_png(&img).map_err(|e| e.to_string())?;
                Ok(Polled::Share(ClipboardContent::Image { width: img.width, height: img.height, png }))
            }
            ClipData::Files(roots) => {
                let listing = files::list(&roots)?;
                if let Some(why) = settings.refuse_files(listing.bytes()) {
                    let what = Copied::Files {
                        files: listing.entries.iter().filter(|e| !e.dir).count(),
                        bytes: listing.bytes(),
                    };
                    return Ok(Polled::Refused { what, why });
                }
                let offer = self.next_offer.fetch_add(1, Ordering::SeqCst);
                let (entries, files) = listing.offer();
                let mut offers = self.offers.lock().unwrap_or_else(|e| e.into_inner());
                offers.push_back((offer, files));
                while offers.len() > KEEP_OFFERS {
                    offers.pop_front();
                }
                Ok(Polled::Share(ClipboardContent::Files { offer, entries }))
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Board> {
        self.board.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn hash_of(data: &ClipData) -> u64 {
    let mut h = DefaultHasher::new();
    data.hash(&mut h);
    h.finish()
}

fn from_content(content: ClipboardContent) -> Result<ClipData, String> {
    match content {
        ClipboardContent::Text(t) => Ok(ClipData::Text(t)),
        ClipboardContent::Image { png, .. } => decode_png(&png).map(ClipData::Image),
        ClipboardContent::Files { .. } => Err("files are put on the clipboard with write_files".into()),
    }
}

fn encode_png(img: &Image) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, img.width, img.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    // Screenshots compress well even at the fast setting, and copying
    // shouldn't stall on a big one.
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&img.rgba)?;
    writer.finish()?;
    Ok(out)
}

fn decode_png(bytes: &[u8]) -> Result<Image, String> {
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: MAX_IMAGE_BYTES });
    // Whatever the PNG holds (palette, grey, 16-bit), turn it into 8-bit colour.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    // The decoder's own limit leaves out what it is decoded into, and what
    // that becomes: four bytes a pixel.
    let (width, height) = reader.info().size();
    let pixels = u64::from(width) * u64::from(height);
    let size = reader.output_buffer_size().filter(|&s| s <= MAX_IMAGE_BYTES && pixels <= MAX_IMAGE_BYTES as u64 / 4);
    let size = size.ok_or("the image is too large")?;
    let mut buf = vec![0; size];
    let frame = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf.as_chunks::<2>().0.iter().flat_map(|&[g, a]| [g, g, g, a]).collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err("unexpected palette image".into()),
    };
    Ok(Image { width: frame.width, height: frame.height, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;
    use otherdesk_platform::{FilesPut, MemoryClipboard};

    fn image() -> Image {
        let rgba = (0..6u8).flat_map(|i| [i * 40, 255 - i * 40, i, if i == 2 { 0 } else { 255 }]).collect();
        Image { width: 3, height: 2, rgba }
    }

    #[test]
    fn images_survive_png() {
        let img = image();
        assert_eq!(decode_png(&encode_png(&img).unwrap()).unwrap(), img);
    }

    #[test]
    fn only_new_copies_are_shared_and_received_ones_are_not_sent_back() {
        let on = Settings::default();
        let user = MemoryClipboard::new();
        user.set(ClipData::Text("copied before Otherdesk started".into()));
        let shared = SharedClipboard::new(Box::new(user.clone()));
        assert_eq!(shared.poll(true, &on), None);

        user.set(ClipData::Text("hello".into()));
        assert_eq!(shared.poll(true, &on), Some(Polled::Share(ClipboardContent::Text("hello".into()))));
        assert_eq!(shared.poll(true, &on), None);

        // An app putting the same text back is not a new copy.
        user.set(ClipData::Text("hello".into()));
        assert_eq!(shared.poll(true, &on), None);

        // What arrives lands on the clipboard and isn't echoed.
        let png = encode_png(&image()).unwrap();
        shared.apply(ClipboardContent::Image { width: 3, height: 2, png }, |_| unreachable!()).unwrap();
        assert_eq!(user.get(), Some(ClipData::Image(image())));
        assert_eq!(shared.poll(true, &on), None);

        // Copies made while nobody is connected are not sent later.
        user.set(ClipData::Text("while alone".into()));
        assert_eq!(shared.poll(false, &on), None);
        assert_eq!(shared.poll(true, &on), None);
    }

    #[test]
    fn a_small_png_of_a_huge_image_is_turned_down() {
        let png = |width, height| {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.write_header().unwrap().write_chunk(png::chunk::IDAT, b"not much").unwrap();
            decode_png(&bytes)
        };
        // Said before its pixels are looked at, which here are no good. The
        // second has few enough bytes in grey, but not in colour.
        for (width, height) in [(30_000, 30_000), (20_000, 6_800)] {
            assert_eq!(png(width, height), Err("the image is too large".into()), "{width}x{height}");
        }
        assert!(png(1 << 31, 1).is_err());
    }

    #[test]
    fn files_copied_again_are_offered_as_they_are_now() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, b"first").unwrap();
        let on = Settings::default();
        let user = MemoryClipboard::new();
        let shared = SharedClipboard::new(Box::new(user.clone()));
        let copy = |settings: &Settings| {
            user.set(ClipData::Files(vec![file.clone()]));
            shared.poll(true, settings)
        };
        let size = |polled| match polled {
            Some(Polled::Share(ClipboardContent::Files { entries, offer })) => (entries[0].size, offer),
            other => panic!("not offered: {other:?}"),
        };
        let (five, first) = size(copy(&on));
        assert_eq!(five, 5);
        assert_eq!(shared.offered(first, 0), Some(file.clone()));

        // Changed since: no longer what was offered, until it is copied again.
        std::fs::write(&file, b"second, longer").unwrap();
        assert_eq!(shared.offered(first, 0), None, "it would be cut short");
        let (longer, second) = size(copy(&on));
        assert_eq!(longer, 14);
        assert_eq!(shared.offered(second, 0), Some(file.clone()));
        assert_eq!(shared.offered(first, 0), None);

        // Too large, then allowed: copying it again is enough.
        let small = Settings { max_files_bytes: Some(1), ..Settings::default() };
        assert!(matches!(copy(&small), Some(Polled::Refused { .. })));
        assert_eq!(size(copy(&on)).0, 14);

        // Text copied before and after files is news both times.
        let text = ClipData::Text("hello".into());
        user.set(text.clone());
        assert!(shared.poll(true, &on).is_some());
        copy(&on);
        user.set(text);
        assert!(shared.poll(true, &on).is_some(), "the other computer has the files on its clipboard");
    }

    /// A clipboard whose files never get there, as while a paste stalls.
    struct Busy(MemoryClipboard, Arc<Mutex<Vec<std::sync::mpsc::Sender<otherdesk_platform::Result<u64>>>>>);

    impl Clipboard for Busy {
        fn change_count(&mut self) -> otherdesk_platform::Result<u64> {
            self.0.change_count()
        }
        fn read(&mut self) -> otherdesk_platform::Result<Option<ClipData>> {
            self.0.read()
        }
        fn write(&mut self, data: &ClipData) -> otherdesk_platform::Result<()> {
            self.0.write(data)
        }
        fn write_files(
            &mut self,
            _: Vec<otherdesk_platform::VirtualFile>,
            _: Arc<dyn FileSource>,
        ) -> otherdesk_platform::Result<FilesPut> {
            let (tx, rx) = std::sync::mpsc::channel();
            self.1.lock().unwrap().push(tx);
            Ok(FilesPut::later(rx))
        }
    }

    struct NoFiles;

    impl FileSource for NoFiles {
        fn open(&self, _: usize, _: u64) -> std::io::Result<Box<dyn std::io::Read + Send>> {
            Err(std::io::ErrorKind::NotFound.into())
        }
    }

    #[test]
    fn copies_are_shared_while_files_wait_for_the_clipboard() {
        let user = MemoryClipboard::new();
        let waiting = Arc::default();
        let shared = SharedClipboard::new(Box::new(Busy(user.clone(), Arc::clone(&waiting))));
        std::thread::scope(|s| {
            let put = s.spawn(|| {
                shared.apply(ClipboardContent::Files { offer: 1, entries: Vec::new() }, |_| Arc::new(NoFiles))
            });
            while waiting.lock().unwrap().is_empty() {
                std::thread::yield_now();
            }
            user.set(ClipData::Text("copied meanwhile".into()));
            let got = shared.poll(true, &Settings::default());
            assert!(!put.is_finished(), "polled while the files wait");
            assert_eq!(got, Some(Polled::Share(ClipboardContent::Text("copied meanwhile".into()))));
            assert_eq!(put.join().unwrap(), Ok(()), "and they aren't waited for forever");
        });
    }

    #[test]
    fn files_follow_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bin");
        std::fs::write(&file, [0u8; 2000]).unwrap();
        let user = MemoryClipboard::new();
        let shared = SharedClipboard::new(Box::new(user.clone()));

        let off = Settings { share_files: false, ..Settings::default() };
        user.set(ClipData::Files(vec![file.clone()]));
        assert_eq!(shared.poll(true, &off), None);
        assert_eq!(shared.latest_offer(), None);

        let small = Settings { max_files_bytes: Some(1000), ..Settings::default() };
        user.set(ClipData::Files(vec![dir.path().to_owned()]));
        match shared.poll(true, &small) {
            Some(Polled::Refused { what: Copied::Files { files: 1, bytes: 2000 }, why }) => {
                assert!(why.contains("limit"))
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(shared.latest_offer(), None, "nothing offered");

        user.set(ClipData::Files(vec![file]));
        assert!(matches!(shared.poll(true, &Settings::default()), Some(Polled::Share(ClipboardContent::Files { .. }))));
        assert!(shared.latest_offer().is_some());
    }
}
