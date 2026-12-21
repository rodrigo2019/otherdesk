//! A watched stream written down, picture by picture.
//!
//! With `OTHERDESK_STREAM_TRACE` naming a file, the computer watching
//! appends a line for each picture: when it came and how long the network
//! was waited on for it, its size, how long the decoder's call took, when
//! the graphics chip had decoded it and when the window had drawn it; and
//! a line for each report the other computer sends about its own side, for
//! whatever else comes with the pictures (thumbnails of its monitors, its
//! pointer's shape), for what this computer asks of it, and for each mouse
//! button or key sent to it and each tenth of a second the pointer moves.
//! That tells a picture that came late (the other computer or the network)
//! from one shown late (this one). Times are in ms from the first line,
//! each line's the moment of what it tells; nothing of the pictures or of
//! what was typed is written.
//! docs/DEVELOPMENT.md says how to read it.

use std::fmt::Display;
use std::io::Write;
use std::sync::{OnceLock, mpsc};
use std::time::{Duration, Instant};

use otherdesk_platform::Decoding;

use crate::node::spawn;

/// The longest a decoder's picture is waited for.
const DECODING: Duration = Duration::from_millis(500);

pub(super) struct Trace {
    start: Instant,
    lines: mpsc::Sender<String>,
    decoding: mpsc::Sender<(u64, Decoding, Instant)>,
}

/// The trace `OTHERDESK_STREAM_TRACE` asks for, if any.
pub(super) fn get() -> Option<&'static Trace> {
    static TRACE: OnceLock<Option<Trace>> = OnceLock::new();
    TRACE
        .get_or_init(|| {
            let path = std::env::var_os("OTHERDESK_STREAM_TRACE")?;
            let file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
            Some(Trace::to(file))
        })
        .as_ref()
}

fn stamp(start: Instant, at: Instant, what: impl Display) -> String {
    format!("{:.1} {what}", at.saturating_duration_since(start).as_secs_f64() * 1000.)
}

impl Trace {
    fn to(file: impl Write + Send + 'static) -> Self {
        let start = Instant::now();
        let (lines, written) = mpsc::channel::<String>();
        // Written from a thread of its own: the stream never waits on a disk.
        spawn("otherdesk-trace", move || {
            let mut file = std::io::BufWriter::new(file);
            loop {
                match written.recv_timeout(Duration::from_millis(200)) {
                    Ok(line) => drop(writeln!(file, "{line}")),
                    Err(mpsc::RecvTimeoutError::Timeout) => drop(file.flush()),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        // Waited for on another: a graphics chip decodes after the decoder's
        // call returns, while the stream goes on.
        let (decoding, marks) = mpsc::channel::<(u64, Decoding, Instant)>();
        let to = lines.clone();
        spawn("otherdesk-trace-decoded", move || {
            for (n, mark, arrived) in marks {
                let whole = mark.wait(Instant::now() + DECODING);
                let now = Instant::now();
                let after = now.saturating_duration_since(arrived).as_secs_f64() * 1000.;
                let _ = to.send(stamp(start, now, format_args!("decoded n={n} after={after:.1} whole={whole}")));
            }
        });
        Self { start, lines, decoding }
    }

    /// A line for what happened at `at`.
    pub(super) fn line(&self, at: Instant, what: impl Display) {
        let _ = self.lines.send(stamp(self.start, at, what));
    }

    /// A line once picture `n`, which arrived at `arrived`, is decoded.
    pub(super) fn decoded(&self, n: u64, decoding: Decoding, arrived: Instant) {
        let _ = self.decoding.send((n, decoding, arrived));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Written(Arc<Mutex<Vec<u8>>>);

    impl Write for Written {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn each_line_has_its_own_moment_in_ms_from_the_start() {
        let written = Written::default();
        let trace = Trace::to(written.clone());
        trace.line(trace.start + Duration::from_micros(33_333), "pic n=1 kind=delta bytes=412345");
        trace.line(trace.start, format_args!("report {:?}", otherdesk_proto::StreamReport::default()));
        // A picture decoded on the CPU is whole when the decoder returns.
        trace.decoded(1, Decoding::default(), trace.start);
        let text = || String::from_utf8(written.0.lock().unwrap().clone()).unwrap();
        crate::node::tests::wait_for("the trace's lines", || text().lines().count() == 3);
        let text = text();
        assert!(text.contains("33.3 pic n=1 kind=delta bytes=412345\n"), "{text}");
        assert!(text.contains("0.0 report StreamReport {"), "{text}");
        assert!(text.contains(" decoded n=1 after="), "{text}");
        assert!(text.contains(" whole=true\n"), "{text}");
    }
}
