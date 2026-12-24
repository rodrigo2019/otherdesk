//! Tries the virtual display out on a real computer: how long it takes to
//! turn on and off, and whether the monitors come back every time, also
//! when the program that turned it on is killed.
//!
//! ```text
//! virtual_display install MttVDD.inf
//! virtual_display test 2880x1800@120
//! virtual_display uninstall
//! ```
//!
//! As administrator. The test leaves the computer's own monitors as they are
//! the first time, makes them secondary the second and turns them off the
//! third.

#[cfg(windows)]
fn main() {
    if let Err(e) = windows::run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Only on Windows.");
}

#[cfg(windows)]
mod windows {
    use std::error::Error;
    use std::io::{BufRead, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use otherdesk_platform::virtual_display::{self as vd, Mode, OwnMonitors, State, VirtualDisplay};

    type Result<T> = std::result::Result<T, Box<dyn Error>>;

    /// How long it stays on each time.
    const LOOK: Duration = Duration::from_secs(5);
    /// The monitors come back after this whatever happens.
    const AT_MOST: Duration = Duration::from_secs(45);
    const TIMES: [OwnMonitors; 3] = [OwnMonitors::Unchanged, OwnMonitors::Secondary, OwnMonitors::Off];

    pub fn run() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match args[..] {
            ["install", inf] => {
                vd::install(Path::new(inf))?;
                println!("Installed, and turned off. Monitors: {:?}", vd::shown()?);
            }
            ["uninstall"] => {
                vd::uninstall()?;
                println!("Removed.");
            }
            ["status"] => println!("{:?}. Monitors: {:?}", vd::state()?, vd::shown()?),
            ["off"] => {
                vd::turn_off()?;
                println!("Off. Monitors: {:?}", vd::shown()?);
            }
            ["test", mode] => test(mode.parse()?)?,
            // The two below are started by `test`.
            ["hold", mode] => {
                let _guard = guard()?;
                let _display = VirtualDisplay::turn_on(mode.parse()?, OwnMonitors::Off)?;
                println!("on");
                std::io::stdout().flush()?;
                std::thread::sleep(AT_MOST);
            }
            ["guard", pid] => {
                let result = vd::guard(pid.parse()?, AT_MOST);
                match result {
                    Ok(true) => report()?.line("guard: put the monitors back")?,
                    Ok(false) => {}
                    Err(e) => report()?.line(&format!("guard: FAILED: {e}"))?,
                }
            }
            _ => return Err("install INF | uninstall | status | off | test WIDTHxHEIGHT@HZ".into()),
        }
        Ok(())
    }

    /// A second program that puts the monitors back if this one can't.
    fn guard() -> Result<Child> {
        let pid = std::process::id().to_string();
        Ok(Command::new(std::env::current_exe()?).args(["guard", &pid]).stdout(Stdio::null()).spawn()?)
    }

    /// What happened, on the screen and in a file: the screen may be off.
    struct Report(PathBuf);

    impl Report {
        fn line(&self, text: &str) -> Result<()> {
            println!("{text}");
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&self.0)?;
            writeln!(file, "{text}")?;
            Ok(())
        }
    }

    fn report() -> Result<Report> {
        Ok(Report(std::env::current_exe()?.with_file_name("virtual-display-test.txt")))
    }

    fn test(mode: Mode) -> Result<()> {
        if vd::state()? != State::Off {
            return Err(format!("it is {:?}: install it first, or turn it off", vd::state()?).into());
        }
        let report = report()?;
        let before = vd::shown()?;
        report.line(&format!("Testing {mode}. Monitors before: {before:?}"))?;
        let mut wrong = 0;
        for own in TIMES {
            if let Err(e) = on_and_off(mode, own, &before, &report) {
                wrong += 1;
                report.line(&format!("{own:?}: FAILED: {e}"))?;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        if let Err(e) = crash(mode, &before, &report) {
            wrong += 1;
            report.line(&format!("crash: FAILED: {e}"))?;
        }
        report.line(&format!("At the end: {:?}. Monitors: {:?}", vd::state()?, vd::shown()?))?;
        if wrong > 0 {
            return Err(format!("{wrong} of {} failed", TIMES.len() + 1).into());
        }
        report.line("All went well.")
    }

    fn on_and_off(mode: Mode, own: OwnMonitors, before: &[vd::Shown], report: &Report) -> Result<()> {
        let mut guard = guard()?;
        let result = (|| {
            let start = Instant::now();
            let display = VirtualDisplay::turn_on(mode, own)?;
            let on = start.elapsed();
            let shown = vd::shown()?;
            std::thread::sleep(LOOK);
            let start = Instant::now();
            drop(display);
            let off = start.elapsed();
            report.line(&format!("{own:?}: on in {} ms {shown:?}, off in {} ms", on.as_millis(), off.as_millis()))?;
            same_as(before)
        })();
        // Everything is back: nothing left for it to do.
        if vd::state()? != State::On {
            let _ = guard.kill();
            let _ = guard.wait();
        }
        result
    }

    /// Kills the program that has it on, and waits for the guard.
    fn crash(mode: Mode, before: &[vd::Shown], report: &Report) -> Result<()> {
        let mut holder =
            Command::new(std::env::current_exe()?).args(["hold", &mode.to_string()]).stdout(Stdio::piped()).spawn()?;
        let mut line = String::new();
        BufReader::new(holder.stdout.take().ok_or("no output")?).read_line(&mut line)?;
        if line.trim() != "on" {
            holder.wait()?;
            return Err("it didn't turn on".into());
        }
        std::thread::sleep(LOOK);
        let start = Instant::now();
        holder.kill()?;
        holder.wait()?;
        let mut last = String::new();
        while start.elapsed() < Duration::from_secs(25) {
            let now = (vd::state()?, vd::shown());
            if now.0 == State::Off && now.1.as_ref().is_ok_and(|shown| shown == before) {
                report.line(&format!("crash: monitors back {} ms after it was killed", start.elapsed().as_millis()))?;
                // The guard may not be done: they have to stay that way.
                std::thread::sleep(Duration::from_secs(3));
                return same_as(before);
            }
            last = format!("{now:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        vd::turn_off()?;
        Err(format!("the guard didn't put the monitors back: {last}").into())
    }

    /// The monitors may take a moment to be as they were.
    fn same_as(before: &[vd::Shown]) -> Result<()> {
        let start = Instant::now();
        loop {
            let now = vd::shown()?;
            if now == before {
                return Ok(());
            }
            if start.elapsed() > Duration::from_secs(5) {
                return Err(format!("the monitors aren't as they were: {now:?}").into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
