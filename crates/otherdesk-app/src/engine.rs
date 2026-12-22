//! Otherdesk itself, running behind the window.
//!
//! Starting it, following what changes and doing what the window asks can
//! each wait on the network, the disk or Windows, so none of it runs on the
//! window's thread: what comes of it is posted back to the window.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use otherdesk_core::{Error, Event, N0_SERVERS, Node, NodeConfig, UpdateReply, Updater};
use otherdesk_update::Updates;
use rune::{AppHandle, TextEdit};

use crate::home_lock::{self, HomeLock};
use crate::paused;
use crate::{Service, Ui, find, log, sentence};

/// How long to wait for another copy to let go of the data folder: one
/// that is quitting, or that setup is replacing.
const HANDOVER: Duration = Duration::from_secs(5);

type Job = Box<dyn FnOnce(&Node) -> Result<(), Error> + Send>;

#[derive(Clone)]
pub struct Engine(Arc<Shared>);

struct Shared {
    /// `AppHandle` can be sent to a thread but not shared by several.
    handle: Mutex<AppHandle<Ui>>,
    home: PathBuf,
    updates: Updates,
    running: Mutex<Running>,
    jobs: Sender<Job>,
}

#[derive(Default)]
struct Running {
    node: Option<Node>,
    /// Kept from the first try on: trying again needs no second one.
    lock: Option<HomeLock>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        log::note(&format!("can't start a thread for {name}: {e}"));
    }
}

impl Engine {
    pub fn new(handle: AppHandle<Ui>, home: PathBuf, updates: Updates) -> Engine {
        let (jobs, asked) = mpsc::channel();
        let engine =
            Engine(Arc::new(Shared { handle: Mutex::new(handle), home, updates, running: Mutex::default(), jobs }));
        let worker = engine.clone();
        spawn("otherdesk-asked", move || worker.work(asked));
        engine
    }

    pub fn handle(&self) -> AppHandle<Ui> {
        locked(&self.0.handle).clone()
    }

    /// Starts Otherdesk, or tries again. When it can't, the window opens and
    /// says why, also when only the tray icon was there.
    pub fn start(&self) {
        let me = self.clone();
        spawn("otherdesk-start", move || {
            let service = Service::now();
            me.handle().update(move |s: &mut Ui, _| s.service = service);
            let mut running = locked(&me.0.running);
            if running.node.is_some() {
                return;
            }
            match me.try_start(&mut running) {
                Ok(()) => {}
                Err(why) => {
                    log::note(&format!("couldn't start: {why}"));
                    let handle = me.handle();
                    handle.update(move |s: &mut Ui, _| {
                        s.failed = Some(why);
                        s.update_tray();
                    });
                    handle.open();
                }
            }
        });
    }

    fn try_start(&self, running: &mut Running) -> Result<(), String> {
        if running.lock.is_none() {
            let until = Instant::now() + HANDOVER;
            running.lock = Some(loop {
                match home_lock::hold(&self.0.home) {
                    Ok(lock) => break lock,
                    Err(home_lock::InUse) if Instant::now() < until => std::thread::sleep(Duration::from_millis(200)),
                    Err(home_lock::InUse) => {
                        return Err("another copy of Otherdesk is already running on this computer. It may be \
                                    `otherdesk run` in a terminal, or an Otherdesk started as administrator, \
                                    with a tray icon of its own. Quit it, then try again"
                            .into());
                    }
                }
            });
        }
        let (changed, changes) = mpsc::channel();
        let notify = move |event: Event| {
            // Whether that opens the window is for the queue to say.
            let (Event::Changed | Event::PairingRequested { .. }) = event;
            let _ = changed.send(());
        };
        let config = NodeConfig { home: self.0.home.clone(), updater: Some(self.updater()), ..NodeConfig::default() };
        let node = Node::start(config, notify).map_err(|e| e.to_string())?;
        // Paused when it last ran: still paused, whatever was left on.
        let paused = paused::now(&self.0.home)
            .map_err(Error::from)
            .and_then(|paused| paused.map(|_| paused::pause(&self.0.home, &node)).transpose());
        let paused = match paused {
            Ok(paused) => paused,
            Err(e) => {
                node.shutdown();
                return Err(format!("sharing was paused, and that can't be kept: {e}"));
            }
        };
        running.node = Some(node.clone());

        // The relay in use shows where it is typed.
        let relay = node.settings().internet.filter(|server| server != N0_SERVERS);
        let net = node.snapshot();
        log::know(&net);
        self.handle().update(move |s: &mut Ui, _| {
            if let Some(relay) = relay {
                s.relay = TextEdit::new(crate::relay_as_typed(&relay));
            }
            s.failed = None;
            s.paused = paused;
            s.follow(net);
        });
        let handle = self.handle();
        spawn("otherdesk-follow", move || follow(&node, &changes, &handle));
        let handle = self.handle();
        spawn("otherdesk-looking", move || {
            std::thread::sleep(find::LOOKING);
            handle.update(|s: &mut Ui, _| s.find.looked_long = true);
        });
        Ok(())
    }

    /// Does `job` after what was asked before it. What goes wrong shows in
    /// the window.
    pub fn ask(&self, job: impl FnOnce(&Node) -> Result<(), Error> + Send + 'static) {
        let _ = self.0.jobs.send(Box::new(job));
    }

    /// Stops sharing the screen and files, or shares again what was shared.
    /// When it can't, the window opens and says so, also when it was asked in
    /// the tray: nobody should think a screen is hidden that isn't.
    pub fn pause(&self, pause: bool) {
        let (home, handle) = (self.0.home.clone(), self.handle());
        self.ask(move |node| {
            let done = if pause { paused::pause(&home, node).map(|_| ()) } else { paused::resume(&home, node) };
            let failed = done.err().map(|e| {
                log::note(&format!("couldn't {} sharing: {e}", if pause { "pause" } else { "resume" }));
                paused::failed(pause, paused::shares(&node.settings()), &e)
            });
            let open = failed.is_some().then(|| handle.clone());
            let now = paused::now(&home).ok().flatten();
            handle.update(move |s: &mut Ui, _| {
                s.paused = now;
                if failed.is_some() {
                    s.error = failed;
                }
                s.update_tray();
            });
            if let Some(window) = open {
                window.open();
            }
            Ok(())
        });
    }

    /// Does `job` now, beside anything else: for what mustn't wait for a
    /// slow job, or is one.
    pub fn ask_apart(&self, job: impl FnOnce(&Node) -> Result<(), Error> + Send + 'static) {
        let me = self.clone();
        spawn("otherdesk-asked-apart", move || me.run(Box::new(job)));
    }

    fn work(&self, asked: Receiver<Job>) {
        for job in asked {
            self.run(job);
        }
    }

    fn run(&self, job: Job) {
        let Some(node) = locked(&self.0.running).node.clone() else { return };
        let why = match catch_unwind(AssertUnwindSafe(|| job(&node))) {
            Ok(Ok(())) => return,
            Ok(Err(e)) => {
                log::note(&format!("something asked in the window failed: {e}"));
                e.to_string()
            }
            // The panic itself is in the log.
            Err(_) => "something went wrong in Otherdesk; its logs, under This computer, say what".to_owned(),
        };
        self.handle().update(move |s: &mut Ui, _| s.error = Some(sentence(&why)));
    }

    /// Ends every connection and lets go of the data folder, waiting `most`
    /// at most: the process ends next either way.
    pub fn stop(&self, most: Duration) {
        let (done, stopped) = mpsc::channel();
        let me = self.clone();
        spawn("otherdesk-stop", move || {
            let mut running = locked(&me.0.running);
            if let Some(node) = running.node.take() {
                node.shutdown();
            }
            running.lock = None;
            let _ = done.send(());
        });
        match stopped.recv_timeout(most) {
            Ok(()) => log::note("Otherdesk quit"),
            Err(_) => log::note("Otherdesk quit without waiting for every connection to end"),
        }
    }

    /// What a paired computer asking for the newest Otherdesk gets: the newer
    /// one downloaded and its setup started at once, as "Restart to update"
    /// does (Windows asks the person here first). Where the Otherdesk service
    /// runs, it is asked instead, and updates with nobody here.
    fn updater(&self) -> Updater {
        let handle = Mutex::new(self.handle());
        let updates = self.0.updates.clone();
        Arc::new(move |_: &str| {
            let handle = locked(&handle).clone();
            let current = otherdesk_core::VERSION.to_owned();
            let asked = updates.update_now(move |started| match started {
                Ok(()) => handle.quit(),
                Err(e) => {
                    let message = format!("Couldn't update Otherdesk: {e}.");
                    handle.update(move |s: &mut Ui, _| s.error = Some(message));
                }
            });
            let reply = match asked {
                Ok(Some(release)) => UpdateReply::Started { from: current, to: release.version },
                Ok(None) => UpdateReply::UpToDate { version: current },
                Err(e) => UpdateReply::Refused(e.to_string()),
            };
            log::note(&format!("the answer to a computer asking for the newest Otherdesk: {reply:?}"));
            reply
        })
    }
}

/// Keeps the window showing `node` as it is. Many changes at once are read
/// once.
fn follow(node: &Node, changes: &Receiver<()>, handle: &AppHandle<Ui>) {
    while changes.recv().is_ok() {
        while changes.try_recv().is_ok() {}
        let net = node.snapshot();
        log::know(&net);
        let window = handle.clone();
        handle.update_if(move |s: &mut Ui, _| {
            let changed = s.net.as_ref() != Some(&net);
            if s.follow(net) {
                window.open();
            }
            changed
        });
    }
}
