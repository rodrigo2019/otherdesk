//! What Otherdesk did and what failed, in `logs` in its data folder.
//!
//! The installed app has no console, so everything it prints (this app, the
//! engine under it and Rune) goes to the log instead. Two files of at most
//! [`MOST`] bytes are kept: `otherdesk.log` and, before it,
//! `otherdesk.old.log`.
//!
//! The log never holds what people copy or type, pairing codes or keys:
//! nothing prints those, and [`clean`] takes out the names of copied files
//! and what a panic quotes. Computers' names stay out too, as the last lines
//! are part of "Copy diagnostics": known ones ([`know`]) wherever they are,
//! others where a message is known to name one.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use otherdesk_core::{Snapshot, Status};

use crate::diagnostics::words_out;

const MOST: u64 = 1 << 20;
const NOW: &str = "otherdesk.log";
const BEFORE: &str = "otherdesk.old.log";
/// Longest line kept: enough for any message, not for a runaway one.
const LINE: usize = 1000;

static LOG: OnceLock<Log> = OnceLock::new();
/// What this process prints reaches the log by itself.
static CAPTURED: AtomicBool = AtomicBool::new(false);

struct Log {
    dir: PathBuf,
    most: u64,
    open: Mutex<Option<(File, u64)>>,
    /// Computers' names, and what stands in for each, longest first.
    names: Mutex<Vec<(String, String)>>,
}

/// Stands in for a computer's name.
const COMPUTER: &str = "[a computer]";

/// Starts the log in `home`, with panics in it and, where there is no
/// console or file to print to, everything printed.
pub fn start(home: &Path) {
    if LOG.set(Log::new(home.join("logs"), MOST)).is_err() {
        return;
    }
    if !prints_somewhere() {
        CAPTURED.store(capture_printed(), Ordering::SeqCst);
    }
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let thread = std::thread::current();
        let at = info.location().map(ToString::to_string).unwrap_or_default();
        if let Some(log) = LOG.get() {
            // Straight to the file: the process may be about to end.
            log.write(&format!("panic in {} at {at}: {}", thread.name().unwrap_or("a thread"), panicked(&message)));
        }
        // Where printing reaches the log it would be there twice, with
        // whatever the panic quotes.
        if !CAPTURED.load(Ordering::SeqCst) {
            print(info);
        }
    }));
    note(&format!("Otherdesk {} started", otherdesk_core::VERSION));
}

/// Writes a line to the log, and prints it where that shows.
pub fn note(words: &str) {
    if let Some(log) = LOG.get() {
        log.write(words);
    }
    if !CAPTURED.load(Ordering::SeqCst) {
        eprintln!("otherdesk: {words}");
    }
}

/// Keeps the names of the computers in `net` out of the log from now on,
/// also once they are gone from there.
pub fn know(net: &Snapshot) {
    if let Some(log) = LOG.get() {
        log.know(net);
    }
}

/// Every computer's name known so far, and what stands in for it.
pub fn names() -> Vec<(String, String)> {
    LOG.get().map(|l| l.names().clone()).unwrap_or_default()
}

/// The folder with the log files, once started.
pub fn dir() -> Option<&'static Path> {
    LOG.get().map(|l| l.dir.as_path())
}

/// The last `lines` lines, oldest first.
pub fn tail(lines: usize) -> String {
    LOG.get().map(|l| l.tail(lines)).unwrap_or_default()
}

impl Log {
    fn new(dir: PathBuf, most: u64) -> Log {
        Log { dir, most, open: Mutex::new(None), names: Mutex::default() }
    }

    fn names(&self) -> MutexGuard<'_, Vec<(String, String)>> {
        self.names.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn know(&self, net: &Snapshot) {
        // One only seen on the network is never named here, and anyone there
        // can call theirs what they like.
        let met = net.computers.iter().filter(|c| c.status != Status::Found).map(|c| (&c.name, COMPUTER));
        let mut names = self.names();
        for (name, stand_in) in met.chain([(&net.me.name, "[this computer]")]) {
            if !name.trim().is_empty() && !names.iter().any(|(known, _)| known == name) {
                names.push((name.clone(), stand_in.to_owned()));
                names.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
            }
        }
    }

    /// Failing to log is never a reason to fail.
    fn write(&self, words: &str) {
        let Some(words) = clean(words) else { return };
        let words = words_out(&words, &self.names());
        let line = format!("{} {words}\n", utc(SystemTime::now()));
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        if open.as_ref().is_some_and(|(_, size)| size + line.len() as u64 > self.most) {
            // Closed first: Windows doesn't rename an open file.
            *open = None;
            let _ = std::fs::rename(self.dir.join(NOW), self.dir.join(BEFORE));
        }
        if open.is_none() {
            let _ = std::fs::create_dir_all(&self.dir);
            let Ok(file) = OpenOptions::new().create(true).append(true).open(self.dir.join(NOW)) else { return };
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            *open = Some((file, size));
        }
        if let Some((file, size)) = open.as_mut()
            && file.write_all(line.as_bytes()).is_ok()
        {
            *size += line.len() as u64;
        }
    }

    fn tail(&self, lines: usize) -> String {
        let read = |name| std::fs::read(self.dir.join(name)).unwrap_or_default();
        let all = [read(BEFORE), read(NOW)].concat();
        let all = String::from_utf8_lossy(&all);
        let all: Vec<&str> = all.lines().collect();
        all[all.len().saturating_sub(lines)..].join("\n")
    }
}

/// A printed line as the log keeps it; `None` for one it doesn't.
fn clean(line: &str) -> Option<String> {
    let line = line.trim();
    let words = line.strip_prefix("otherdesk: ").unwrap_or(line);
    // `OTHERDESK_TRACE` follows a paste file by file.
    if words.is_empty() || words.starts_with("otherdesk trace:") {
        return None;
    }
    // Pasting names the file it was on; a file's name is something copied.
    let words = if let Some((_, why)) = words.strip_prefix("could not fetch ").and_then(|w| w.split_once(": ")) {
        format!("could not fetch a pasted file: {why}")
    } else if words.ends_with(" ended early") {
        "a pasted file ended early".to_owned()
    } else if let Some(at) = words.strip_prefix("lost ").and_then(|w| w.rfind(" while pasting it")) {
        format!("lost a pasted file{}", &words["lost ".len() + at..])
    } else {
        unnamed(words)
    };
    Some(words.chars().take(LINE).collect())
}

/// `words` without the computer's name, for the messages that have one. It
/// may be new: a computer can change its name.
fn unnamed(words: &str) -> String {
    const NAMING: [(&str, &str); 5] = [
        ("", " asked for the newest Otherdesk"),
        ("can't wake ", ": "),
        ("can't open a window for ", "'s screen: "),
        ("adding ", " to Explorer's navigation pane: "),
        (" from ", ": "),
    ];
    for (before, after) in NAMING {
        // Whatever was pasted is said before the name.
        let start = match before {
            " from " if words.starts_with("could not paste ") => words.find(before).map(|at| at + before.len()),
            " from " => None,
            _ => words.starts_with(before).then_some(before.len()),
        };
        if let Some(start) = start
            && let Some(len) = words[start..].find(after)
        {
            return format!("{}{COMPUTER}{}", &words[..start], &words[start + len..]);
        }
    }
    words.to_owned()
}

/// What a panic says, without the values it quotes: slicing text quotes the
/// text, and a failed comparison prints both sides on lines of their own.
fn panicked(message: &str) -> &str {
    let first = message.lines().next().unwrap_or_default();
    let quotes = ["byte index", "char boundary", "when slicing", "out of bounds of"].iter().any(|w| first.contains(w));
    match first.find(['`', '\'']) {
        Some(at) if quotes => first[..at].trim_end(),
        _ => first,
    }
}

/// `2026-12-21T19:53:02Z`.
fn utc(at: SystemTime) -> String {
    let s = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    // Days to a date, counting years from March so that leap days come last
    // (Howard Hinnant's `civil_from_days`).
    let days = s / 86_400 + 719_468;
    let era = days / 146_097;
    let doe = days % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + u64::from(month <= 2);
    let mut out = String::new();
    let _ = write!(out, "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", s / 3600 % 24, s / 60 % 60, s % 60);
    out
}

/// Whether what this process prints goes anywhere: a console, or a file or
/// pipe it was started with.
fn prints_somewhere() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let handle = std::io::stderr().as_raw_handle();
        !handle.is_null() && handle.addr() != usize::MAX
    }
    #[cfg(not(windows))]
    true
}

/// Sends what this process prints to the log, line by line. False when it
/// can't.
fn capture_printed() -> bool {
    let Ok((reader, writer)) = std::io::pipe() else { return false };
    if !print_to(writer) {
        return false;
    }
    let reading = std::thread::Builder::new().name("otherdesk-log".into()).spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        // Reads for as long as the process runs: printing to a pipe nobody
        // reads would fail, and that is a panic.
        while matches!(reader.read_until(b'\n', &mut line), Ok(1..)) {
            if let Some(log) = LOG.get() {
                log.write(&String::from_utf8_lossy(&line));
            }
            line.clear();
        }
    });
    reading.is_ok()
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn print_to(writer: std::io::PipeWriter) -> bool {
    use std::os::windows::io::IntoRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{STD_ERROR_HANDLE, SetStdHandle};
    // SAFETY: the handle is an open pipe that this process owns and, given
    // up by `into_raw_handle`, never closes.
    unsafe { SetStdHandle(STD_ERROR_HANDLE, HANDLE(writer.into_raw_handle())) }.is_ok()
}

#[cfg(not(windows))]
fn print_to(_: std::io::PipeWriter) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_log_starts_over_when_full_and_keeps_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(dir.path().join("logs"), 200);
        for i in 0..20 {
            log.write(&format!("line {i}"));
        }
        let size = |name| std::fs::metadata(log.dir.join(name)).unwrap().len();
        assert!(size(NOW) <= 200 && size(BEFORE) <= 200);
        let last = log.tail(3);
        assert_eq!(
            last.lines().map(|l| l.split_once(' ').unwrap().1).collect::<Vec<_>>(),
            ["line 17", "line 18", "line 19"]
        );
        // Another run goes on where this one stopped.
        let again = Log::new(log.dir.clone(), 200);
        again.write("line 20");
        assert!(again.tail(2).contains("line 19") && again.tail(2).contains("line 20"));
    }

    #[test]
    fn names_of_copied_files_and_quoted_text_stay_out() {
        assert_eq!(clean("otherdesk: can't save the settings: denied\n").unwrap(), "can't save the settings: denied");
        for line in [
            "otherdesk: could not fetch Payslip.pdf: timed out",
            "otherdesk: Payslip.pdf ended early",
            "otherdesk: lost Payslip.pdf while pasting it: reset",
        ] {
            let kept = clean(line).unwrap();
            assert!(!kept.contains("Payslip") && kept.contains("pasted file"), "{kept}");
        }
        assert!(clean("otherdesk: could not fetch Payslip.pdf: timed out").unwrap().ends_with("timed out"));
        assert_eq!(clean("otherdesk trace: 1.000 reading Payslip.pdf"), None);
        assert_eq!(clean("  \r\n"), None);

        let text = String::from("sécret");
        let caught = std::panic::catch_unwind(|| text[..2].len()).unwrap_err();
        let message = caught.downcast_ref::<String>().unwrap();
        assert!(message.contains('é'));
        assert!(!panicked(message).contains('é'), "{}", panicked(message));
        // Older Rust quoted all of it.
        assert_eq!(
            panicked("byte index 2 is not a char boundary; it is inside 'é' (bytes 1..3) of `sécret`"),
            "byte index 2 is not a char boundary; it is inside"
        );
        assert_eq!(
            panicked("assertion `left == right` failed\n  left: 1\n right: 2"),
            "assertion `left == right` failed"
        );
    }

    #[test]
    fn names_of_computers_stay_out_also_once_they_are_gone() {
        // Where a message names one, whether it is known or not.
        for (line, kept) in [
            ("NEW PC asked for the newest Otherdesk", "[a computer] asked for the newest Otherdesk"),
            ("can't wake NEW PC: not found", "can't wake [a computer]: not found"),
            ("can't open a window for NEW PC's screen: no", "can't open a window for [a computer]'s screen: no"),
            (
                "adding NEW PC to Explorer's navigation pane: no",
                "adding [a computer] to Explorer's navigation pane: no",
            ),
            ("could not paste 2 files from NEW PC: busy", "could not paste 2 files from [a computer]: busy"),
            ("can't read the settings: from here", "can't read the settings: from here"),
        ] {
            assert_eq!(clean(&format!("otherdesk: {line}")).unwrap(), kept);
        }
        // Anywhere else, the ones that were in the window once.
        let mut ui = crate::Ui::new();
        crate::scene_computers(&mut ui);
        let mut net = ui.net.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(dir.path().join("logs"), MOST);
        log.know(&net);
        net.computers.clear();
        log.know(&net);
        log.write("mounting in C:\\Peers\\MEDIA-PC as a drive for LAPTOP, on DESK-A");
        let line = log.tail(1);
        assert!(
            line.ends_with("mounting in C:\\Peers\\[a computer] as a drive for [a computer], on [this computer]"),
            "{line}"
        );
    }

    #[test]
    fn times_are_written_in_utc() {
        assert_eq!(utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(utc(UNIX_EPOCH + Duration::from_secs(1_709_210_096)), "2024-02-29T12:34:56Z");
        assert_eq!(utc(UNIX_EPOCH + Duration::from_secs(1_798_761_599)), "2026-12-31T23:59:59Z");
    }
}
