//! How this copy was started, and whether it is the one to run.

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

/// Rune's options that draw sample states. Rune reads them only in debug
/// builds; an installed copy given one must not start as a normal app.
const SAMPLE: [&str; 11] = [
    "--scene",
    "--snap",
    "--list-scenes",
    "--tree",
    "--script",
    "--strip",
    "--video",
    "--out",
    "--frames",
    "--trace",
    "--html",
];

/// How long drawing without a window may take before it is given up. The
/// first run after a build loads fonts and shaders, on a busy computer too.
const DRAWING: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Launch {
    /// Shows a sample state: no network, no tray icon, nothing saved.
    pub sample: bool,
    /// Draws or lists samples without a window.
    pub headless: bool,
    /// Started with Windows: only the tray icon, until it's clicked, a
    /// computer asks to pair or something goes wrong.
    pub tray_only: bool,
}

impl Launch {
    pub fn read<A: AsRef<OsStr>>(args: impl IntoIterator<Item = A>) -> Launch {
        let mut launch = Launch { sample: false, headless: false, tray_only: false };
        for arg in args {
            let Some(arg) = arg.as_ref().to_str() else { continue };
            launch.tray_only |= arg == "--tray";
            if SAMPLE.contains(&arg) {
                launch.sample = true;
                launch.headless |= arg != "--scene";
            }
        }
        launch
    }
}

/// Ends this process if drawing without a window doesn't finish.
pub fn give_up_drawing() {
    std::thread::spawn(|| {
        std::thread::sleep(DRAWING);
        eprintln!("otherdesk: gave up drawing after {} seconds", DRAWING.as_secs());
        std::process::exit(3);
    });
}

/// What the running copy is known by, so that a second launch finds it. A
/// copy on another data folder (`OTHERDESK_HOME`) is a different Otherdesk
/// and runs beside it.
pub fn instance_id(home: &Path) -> String {
    // FNV-1a: only has to be the same in every build.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in home.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase().bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("io.github.otherdesk.{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_never_start_a_second_otherdesk() {
        assert_eq!(Launch::read([""; 0]), Launch { sample: false, headless: false, tray_only: false });
        assert_eq!(Launch::read(["--tray"]), Launch { sample: false, headless: false, tray_only: true });
        assert_eq!(Launch::read(["--scene", "files"]), Launch { sample: true, headless: false, tray_only: false });
        // `--snap` alone draws the first state: it is a sample too.
        assert_eq!(Launch::read(["--snap", "ui.png"]), Launch { sample: true, headless: true, tray_only: false });
        assert!(Launch::read(["--list-scenes"]).headless);
    }

    #[test]
    fn each_data_folder_is_an_otherdesk_of_its_own() {
        let id = instance_id(Path::new(r"C:\Users\a\AppData\Roaming\Otherdesk"));
        assert_eq!(id, instance_id(Path::new(r"c:\users\A\AppData\Roaming\Otherdesk\")));
        assert_ne!(id, instance_id(Path::new(r"C:\temp\second")));
    }
}
