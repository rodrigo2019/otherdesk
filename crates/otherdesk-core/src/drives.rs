//! Paired computers' drives: serving this computer's files to the ones
//! allowed to open them, and showing theirs here as a drive.
//!
//! Opening another computer's drives uses a connection of its own: after
//! `OpenDrives`, it carries file requests one way and their answers the
//! other, many at a time. The computer whose files they are answers as the
//! person signed in there, so whatever that person can open, change or
//! delete, a paired computer can too, once this is turned on there.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::net::TcpStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use otherdesk_platform::{DriveSource, MountedDrive};
use otherdesk_proto::{
    FsError, FsInfo, FsOk, FsOp, FsReply, FsRequest, Message, PROTOCOL_VERSION, ProtoError, read_fs_reply,
    read_fs_request, read_message, write_fs_reply, write_fs_request, write_message,
};

use crate::identity::DeviceId;
use crate::node::{CONNECT_TIMEOUT, HANDSHAKE_TIMEOUT, Inner, Phase, spawn};
use crate::secure::{self, Channel, SecureWriter};

/// How often an idle drives connection says it is still there.
const PING_EVERY: Duration = Duration::from_secs(20);
/// A drives connection with nothing received for this long is gone.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long one request may take: a slow disk, a big read.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Requests the computer whose files they are works on at once.
const WORKERS: usize = 8;
/// How long a request may wait for its turn. The other computer gives up on
/// it after [`CALL_TIMEOUT`], and says it failed: it must not be done later.
const MAX_WAIT: Duration = Duration::from_secs(CALL_TIMEOUT.as_secs() * 3 / 4);
/// Most files one connection may hold open.
const MAX_OPEN: usize = 10_000;
/// Most bytes one read answers with; Explorer asks for far less.
const MAX_READ: u32 = 16 << 20;
/// How long to wait before connecting again to drives whose connection was
/// lost, or couldn't be made: longer each time, and then the last.
const AGAIN: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// Marks a link in [`FsInfo::attributes`] (Windows'
/// `FILE_ATTRIBUTE_REPARSE_POINT`): a junction, symlink or mounted volume.
/// The rest of its details are those of what it points to.
const LINK: u32 = 0x400;
/// Most deletions asked about and not carried out that we remember.
const MAX_ASKED: usize = 10_000;

/// Another computer's drives as seen here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveState {
    /// Connecting and making the drive.
    Opening,
    /// Its drives are here, at this path (`Z:`).
    Ready(String),
    /// They can't be shown here, and why.
    Failed(String),
}

/// A paired computer's drives shown here (or on their way).
pub(crate) struct Mount {
    /// The connection they came with: a newer one replaces them.
    pub(crate) serial: u64,
    /// Which try at showing them this is: an older one's outcome is not
    /// for here.
    attempt: u64,
    pub(crate) state: DriveState,
    drive: Option<Box<dyn MountedDrive>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// Showing other computers' drives here.

/// A paired computer said whether we may open its drives.
pub(crate) fn offered(inner: &Arc<Inner>, peer: DeviceId, serial: u64, open: bool) {
    if !open {
        return forget(inner, peer, None);
    }
    if inner.mounter.is_none() {
        return;
    }
    let attempt = inner.next_serial.fetch_add(1, Ordering::SeqCst);
    let (name, replaced) = {
        let mut st = inner.state();
        let Some(session) = st.sessions.get(&peer).filter(|s| s.serial == serial && s.phase == Phase::Connected) else {
            return;
        };
        let name = session.name.clone();
        // Already there or on its way; one that failed is tried again.
        if st.mounts.get(&peer).is_some_and(|m| m.serial == serial && !matches!(m.state, DriveState::Failed(_))) {
            return;
        }
        let replaced = st.mounts.insert(peer, Mount { serial, attempt, state: DriveState::Opening, drive: None });
        (name, replaced)
    };
    // Unmounting waits for operations under way: not with the state locked.
    drop(replaced);
    inner.changed();
    show(inner, peer, name, attempt, false);
}

/// Connects to a paired computer's drives and shows them, as try `attempt`.
/// Goes on trying to connect until something else takes its place; `lost`
/// drives start with a wait.
fn show(inner: &Arc<Inner>, peer: DeviceId, name: String, attempt: u64, lost: bool) {
    let weak = Arc::downgrade(inner);
    spawn("otherdesk-mount", move || {
        let mut waits = AGAIN.into_iter().chain(std::iter::repeat(AGAIN[AGAIN.len() - 1]));
        if lost {
            std::thread::sleep(waits.next().expect("goes on forever"));
        }
        loop {
            let Some(inner) = weak.upgrade() else { return };
            let current = |st: &crate::node::State| st.mounts.get(&peer).is_some_and(|m| m.attempt == attempt);
            let Some(mounter) = inner.mounter.clone().filter(|_| current(&inner.state())) else { return };
            let client = DriveClient::connect(&inner, peer);
            // Only connecting is tried again: what keeps drives from being
            // shown here (WinFsp missing, say) doesn't pass by itself.
            let again = client.is_err();
            let result = client.and_then(|client| {
                let drive = mounter.mount(&name, client.clone()).map_err(|e| e.to_string())?;
                Ok((drive, client))
            });
            let mut stale = None;
            let mut shown = None;
            let changed = {
                let mut st = inner.state();
                match st.mounts.get_mut(&peer).filter(|m| m.attempt == attempt) {
                    Some(m) => {
                        let state = match result {
                            Ok((drive, client)) => {
                                let path = drive.path();
                                m.drive = Some(drive);
                                shown = Some(client);
                                DriveState::Ready(path)
                            }
                            Err(e) => DriveState::Failed(e),
                        };
                        let changed = m.state != state;
                        m.state = state;
                        changed
                    }
                    // Taken back, or the connection changed, meanwhile.
                    None => {
                        stale = result.ok();
                        false
                    }
                }
            };
            drop(stale);
            if changed {
                inner.changed();
            }
            if let Some(client) = shown {
                let weak = weak.clone();
                client.when_closed(move || {
                    if let Some(inner) = weak.upgrade() {
                        lost_connection(&inner, peer, attempt);
                    }
                });
                return;
            }
            if !again {
                return;
            }
            drop(inner);
            std::thread::sleep(waits.next().expect("goes on forever"));
        }
    });
}

/// The connection to drives shown here by try `attempt` closed: they go,
/// and come back once there is a new one. When the computer itself is gone,
/// [`forget`] follows.
fn lost_connection(inner: &Arc<Inner>, peer: DeviceId, attempt: u64) {
    let next = inner.next_serial.fetch_add(1, Ordering::SeqCst);
    let (drive, name) = {
        let mut st = inner.state();
        let Some(name) = st.sessions.get(&peer).map(|s| s.name.clone()) else { return };
        let Some(m) = st.mounts.get_mut(&peer).filter(|m| m.attempt == attempt) else { return };
        m.attempt = next;
        m.state = DriveState::Opening;
        (m.drive.take(), name)
    };
    drop(drive);
    inner.changed();
    show(inner, peer, name, next, true);
}

/// Removes a paired computer's drives from here: all of them, or only
/// those that came with connection `serial`.
pub(crate) fn forget(inner: &Inner, peer: DeviceId, serial: Option<u64>) {
    let gone = {
        let mut st = inner.state();
        match st.mounts.get(&peer) {
            Some(m) if serial.is_none_or(|s| s == m.serial) => st.mounts.remove(&peer),
            _ => None,
        }
    };
    // Unmounting waits for operations under way: not with the state locked.
    if let Some(m) = gone {
        drop(m);
        inner.changed();
    }
}

/// A computer no longer paired, known here by `names`: its drives go, and
/// so does what stays of it between connections (its place in Explorer).
pub(crate) fn unpaired(inner: &Inner, peer: DeviceId, names: Vec<String>) {
    forget(inner, peer, None);
    if let Some(mounter) = &inner.mounter {
        for name in names {
            mounter.forget(&name);
        }
    }
}

/// Removes every drive shown here.
pub(crate) fn forget_all(inner: &Inner) {
    let gone: Vec<Mount> = inner.state().mounts.drain().map(|(_, m)| m).collect();
    drop(gone);
}

/// A connection to another computer's drives.
pub(crate) struct DriveClient {
    writer: Mutex<SecureWriter>,
    /// The connection itself, to close it while someone is writing to it.
    tcp: TcpStream,
    shared: Arc<Waiting>,
    next: AtomicU64,
}

/// An answer to a request, and the bytes it brought.
type Reply = (Result<FsOk, FsError>, Vec<u8>);

/// Requests sent and not answered yet.
#[derive(Default)]
struct Waiting {
    replies: Mutex<HashMap<u64, mpsc::Sender<Reply>>>,
    closed: AtomicBool,
    /// What to do once the connection closes.
    then: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Waiting {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Dropping the senders wakes everyone still waiting.
        lock(&self.replies).clear();
    }

    /// Runs what was to be done once closed, if it is, and only once.
    fn closed(&self) {
        if self.closed.load(Ordering::SeqCst) {
            let then = lock(&self.then).take();
            if let Some(then) = then {
                then();
            }
        }
    }
}

impl DriveClient {
    pub(crate) fn connect(inner: &Arc<Inner>, peer: DeviceId) -> Result<Arc<DriveClient>, String> {
        let route = inner
            .state()
            .sessions
            .get(&peer)
            .filter(|s| s.phase == Phase::Connected)
            .map(|s| s.route)
            .ok_or("that computer isn't connected")?;
        let tcp = inner.open(peer, route, crate::internet::Target::Main, CONNECT_TIMEOUT).map_err(|e| e.to_string())?;
        let setup = |tcp: &TcpStream| -> io::Result<()> {
            tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
            tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))
        };
        setup(&tcp).map_err(|e| e.to_string())?;
        let mut ch = secure::connect(tcp, &inner.me).map_err(|e| e.to_string())?;
        if ch.remote != peer {
            return Err("a different computer answered".into());
        }
        let unexpected = || "the other computer answered something unexpected".to_owned();
        write_message(&mut ch.writer, &Message::OpenDrives).map_err(|e| e.to_string())?;
        match read_message(&mut ch.reader).map_err(|e| e.to_string())? {
            Message::Hello { version, .. } if version == PROTOCOL_VERSION => {}
            _ => return Err(unexpected()),
        }
        match read_message(&mut ch.reader).map_err(|e| e.to_string())? {
            Message::DrivesStart => {}
            Message::DrivesError(e) => return Err(e),
            _ => return Err(unexpected()),
        }
        let _ = ch.reader.tcp().set_read_timeout(Some(IDLE_TIMEOUT));
        let _ = ch.reader.tcp().set_write_timeout(Some(CALL_TIMEOUT));

        Self::over(ch).map_err(|e| e.to_string())
    }

    /// Sends requests over `ch`, a connection to another computer's drives.
    fn over(ch: Channel) -> io::Result<Arc<DriveClient>> {
        let shared = Arc::new(Waiting::default());
        let tcp = ch.reader.tcp().try_clone()?;
        let client =
            DriveClient { writer: Mutex::new(ch.writer), tcp, shared: shared.clone(), next: AtomicU64::new(1) };
        let client = Arc::new(client);
        let mut reader = ch.reader;
        spawn("otherdesk-drives-in", move || {
            while let Ok((reply, data)) = read_fs_reply(&mut reader) {
                if let Some(tx) = lock(&shared.replies).remove(&reply.id) {
                    let _ = tx.send((reply.result, data));
                }
            }
            shared.close();
            shared.closed();
        });
        let weak = Arc::downgrade(&client);
        spawn("otherdesk-drives-ping", move || ping_loop(weak));
        Ok(client)
    }

    /// Runs `then` when the connection closes, however it does, or now if it
    /// has.
    fn when_closed(&self, then: impl FnOnce() + Send + 'static) {
        *lock(&self.shared.then) = Some(Box::new(then));
        self.shared.closed();
    }
}

fn ping_loop(client: Weak<DriveClient>) {
    loop {
        std::thread::sleep(PING_EVERY);
        let Some(client) = client.upgrade() else { return };
        if client.shared.closed.load(Ordering::SeqCst) {
            return;
        }
        if client.call(FsOp::Ping, &[]).is_err() {
            return client.close();
        }
    }
}

impl Drop for DriveClient {
    fn drop(&mut self) {
        self.close();
    }
}

impl DriveSource for DriveClient {
    fn call(&self, op: FsOp, data: &[u8]) -> Result<(FsOk, Vec<u8>), FsError> {
        let lost = || FsError::Other("the connection to the other computer was lost".into());
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(lost());
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        lock(&self.shared.replies).insert(id, tx);
        // Closed since we looked: nobody would answer.
        if self.shared.closed.load(Ordering::SeqCst) {
            lock(&self.shared.replies).remove(&id);
            return Err(lost());
        }
        let sent = write_fs_request(&mut *lock(&self.writer), &FsRequest { id, op }, data);
        if let Err(e) = sent {
            lock(&self.shared.replies).remove(&id);
            // Nothing was sent of a request that is too large.
            if let ProtoError::TooLarge(_) = e {
                return Err(FsError::Other(e.to_string()));
            }
            self.close();
            return Err(lost());
        }
        match rx.recv_timeout(CALL_TIMEOUT) {
            Ok((result, data)) => result.map(|ok| (ok, data)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                lock(&self.shared.replies).remove(&id);
                Err(FsError::Other("the other computer took too long to answer".into()))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(lost()),
        }
    }

    fn close(&self) {
        self.shared.close();
        // Wakes the reader, and a writer the other computer keeps waiting.
        let _ = self.tcp.shutdown(std::net::Shutdown::Both);
    }
}

// Serving this computer's drives.

/// Answers a paired computer's file requests on the connection it opened
/// for them, until it closes it or may no longer.
pub(crate) fn serve(inner: &Arc<Inner>, remote: DeviceId, mut ch: Channel) {
    let allowed = move |inner: &Inner| inner.settings().share_drives && inner.state().paired.contains(&remote);
    let Some(name) = inner.state().paired.get(&remote).map(|p| p.name.clone()) else {
        let _ = write_message(&mut ch.writer, &Message::DrivesError("this computer isn't paired".into()));
        return ch.writer.shutdown();
    };
    if !allowed(inner) {
        let why = "that computer doesn't let others open its drives";
        let _ = write_message(&mut ch.writer, &Message::DrivesError(why.into()));
        return ch.writer.shutdown();
    }
    if write_message(&mut ch.writer, &Message::DrivesStart).is_err() {
        return;
    }
    let serial = inner.next_serial.fetch_add(1, Ordering::SeqCst);
    inner.state().browsers.push((serial, name));
    inner.changed();

    let _ = ch.reader.tcp().set_read_timeout(Some(IDLE_TIMEOUT));
    let _ = ch.reader.tcp().set_write_timeout(Some(CALL_TIMEOUT));
    let local = Local::default();
    let served = inner.clone();
    answer(ch, move || allowed(&served), move |op, data| local.run(op, data));
    inner.state().browsers.retain(|(s, _)| *s != serial);
    inner.changed();
}

/// Answers the requests that come over `ch` with `run`, until it closes or
/// they are no longer `allowed`. What still waits then is not done: the
/// other computer was told it failed.
fn answer(
    ch: Channel,
    allowed: impl Fn() -> bool + Send + Sync + 'static,
    run: impl Fn(FsOp, &[u8]) -> Answer + Send + Sync + 'static,
) {
    let writer = Arc::new(Mutex::new(ch.writer));
    let (run, allowed) = (Arc::new(run), Arc::new(allowed));
    let over = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<(FsRequest, Vec<u8>, Instant)>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..WORKERS {
        let (rx, writer) = (rx.clone(), writer.clone());
        let (run, allowed, over) = (run.clone(), allowed.clone(), over.clone());
        spawn("otherdesk-drives-work", move || {
            loop {
                let next = lock(&rx).recv();
                let Ok((request, data, at)) = next else { return };
                if over.load(Ordering::SeqCst) {
                    return;
                }
                if !allowed() {
                    return lock(&writer).shutdown();
                }
                let answer = if at.elapsed() < MAX_WAIT {
                    run(request.op, &data)
                } else {
                    Err(FsError::Other("that computer is too busy".into()))
                };
                let mut w = lock(&writer);
                if reply(&mut *w, request.id, answer).is_err() {
                    w.shutdown();
                }
            }
        });
    }
    let mut reader = ch.reader;
    while let Ok((request, data)) = read_fs_request(&mut reader) {
        if !allowed() {
            break;
        }
        // Not in turn with the others: they may all wait for a disk that
        // doesn't answer, and this asks about the connection only.
        if request.op == FsOp::Ping {
            if reply(&mut *lock(&writer), request.id, Ok((FsOk::Done, Vec::new()))).is_err() {
                break;
            }
            continue;
        }
        if tx.send((request, data, Instant::now())).is_err() {
            break;
        }
    }
    over.store(true, Ordering::SeqCst);
    drop(tx);
    lock(&writer).shutdown();
}

/// Answers request `id`. An answer too large to send becomes an error: the
/// folder with a million files doesn't open, and everything else goes on.
fn reply(w: &mut impl io::Write, id: u64, answer: Answer) -> Result<(), ProtoError> {
    let (result, data) = match answer {
        Ok((ok, data)) => (Ok(ok), data),
        Err(e) => (Err(e), Vec::new()),
    };
    match write_fs_reply(w, &FsReply { id, result }, &data) {
        // Found out before anything was sent.
        Err(ProtoError::TooLarge(_)) => {
            let error = FsError::Other("there is too much in that folder to show it from here".into());
            write_fs_reply(w, &FsReply { id, result: Err(error) }, &[])
        }
        sent => sent,
    }
}

/// This computer's files, as one connection uses them.
#[derive(Default)]
struct Local {
    open: Mutex<HashMap<u64, Arc<File>>>,
    next: AtomicU64,
    /// Paths the other computer asked about before deleting them: see
    /// [`Local::ask_to_delete`].
    asked: Mutex<HashSet<String>>,
}

type Answer = Result<(FsOk, Vec<u8>), FsError>;

impl Local {
    fn run(&self, op: FsOp, data: &[u8]) -> Answer {
        let ok = |ok| Ok((ok, Vec::new()));
        match op {
            FsOp::Ping => ok(FsOk::Done),
            FsOp::Stat { path } => ok(FsOk::Info(stat(&path)?)),
            FsOp::List { path } => ok(FsOk::List(list(&path)?)),
            FsOp::Open { path, write, create } => {
                let local = if create { new_path(&path)? } else { file_path(&path)? };
                if !create && fs::metadata(&local).map_err(fs_error)?.is_dir() {
                    return Err(FsError::IsADirectory);
                }
                let file = OpenOptions::new()
                    .read(true)
                    .write(write || create)
                    .create_new(create)
                    .open(&local)
                    .map_err(fs_error)?;
                let info = info_of(name_of(&path), &file.metadata().map_err(fs_error)?);
                let mut open = lock(&self.open);
                if open.len() >= MAX_OPEN {
                    return Err(FsError::Other("too many open files".into()));
                }
                let handle = self.next.fetch_add(1, Ordering::SeqCst) + 1;
                open.insert(handle, Arc::new(file));
                ok(FsOk::Opened { handle, info })
            }
            FsOp::MakeDir { path } => {
                let local = new_path(&path)?;
                fs::create_dir(&local).map_err(fs_error)?;
                ok(FsOk::Info(info_of(name_of(&path), &fs::metadata(&local).map_err(fs_error)?)))
            }
            FsOp::Read { handle, offset, len } => {
                let file = self.file(handle)?;
                let mut buf = vec![0u8; len.min(MAX_READ) as usize];
                let mut got = 0;
                while got < buf.len() {
                    match read_at(&file, &mut buf[got..], offset + got as u64) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(fs_error(e)),
                    }
                }
                buf.truncate(got);
                Ok((FsOk::Data { len: got as u32 }, buf))
            }
            FsOp::Write { handle, offset, within, .. } => {
                let file = self.file(handle)?;
                let size = file.metadata().map_err(fs_error)?.len();
                let offset = offset.unwrap_or(size);
                let len = if within { data.len().min(size.saturating_sub(offset) as usize) } else { data.len() };
                let mut done = 0;
                while done < len {
                    match write_at(&file, &data[done..len], offset + done as u64) {
                        Ok(0) => return Err(FsError::Full),
                        Ok(n) => done += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(fs_error(e)),
                    }
                }
                let info = info_of(String::new(), &file.metadata().map_err(fs_error)?);
                ok(FsOk::Written { len: len as u32, info })
            }
            FsOp::SetSize { handle, size } => {
                let file = self.file(handle)?;
                file.set_len(size).map_err(fs_error)?;
                ok(FsOk::Info(info_of(String::new(), &file.metadata().map_err(fs_error)?)))
            }
            FsOp::SetInfo { path, attributes, created, accessed, modified } => {
                let local = file_path(&path)?;
                set_times(&local, created, accessed, modified)?;
                if let Some(a) = attributes {
                    otherdesk_platform::set_attributes(&local, a & !(0x10 | LINK))
                        .map_err(|e| FsError::Other(e.to_string()))?;
                }
                ok(FsOk::Info(look(name_of(&path), &local)?))
            }
            FsOp::Flush { handle } => {
                self.file(handle)?.sync_all().map_err(fs_error)?;
                ok(FsOk::Done)
            }
            FsOp::Close { handle } => {
                lock(&self.open).remove(&handle);
                ok(FsOk::Done)
            }
            FsOp::Delete { path, dir } => {
                let local = file_path(&path)?;
                // Someone deleting a folder with a link in it, on an
                // Otherdesk that shows links as plain folders, would delete
                // what the link points to, file by file.
                if !lock(&self.asked).remove(&path) && through_link(&local) {
                    return Err(FsError::Denied);
                }
                remove(&local, dir).map_err(fs_error)?;
                ok(FsOk::Done)
            }
            FsOp::Rename { from, to, .. } if from == to => {
                self.ask_to_delete(from)?;
                ok(FsOk::Done)
            }
            FsOp::Rename { from, to, replace } => {
                let (local_from, local_to) = (file_path(&from)?, new_path(&to)?);
                // A change of case only is the same file, not one in the way.
                let same = from.to_lowercase() == to.to_lowercase();
                if !replace && !same && fs::symlink_metadata(&local_to).is_ok() {
                    return Err(FsError::Exists);
                }
                fs::rename(&local_from, &local_to).map_err(fs_error)?;
                ok(FsOk::Done)
            }
            FsOp::Space => {
                let (total, free) = DRIVES
                    .all(A_LOOK)
                    .iter()
                    .filter_map(|(_, drive)| drive.as_ref()?.space)
                    .fold((0, 0), |(t, f), (dt, df)| (t + dt, f + df));
                ok(FsOk::Space { total, free })
            }
        }
    }

    /// Whether `path` can be deleted, which a rename to its own name asks:
    /// Windows wants to know before it deletes something, and only then can
    /// a program be told no. (An Otherdesk that doesn't know the question
    /// renames it, which fails for most of the same reasons.)
    ///
    /// Only an Otherdesk that shows links as links asks, so once it has,
    /// deleting something reached through a link is meant.
    fn ask_to_delete(&self, path: String) -> Result<(), FsError> {
        otherdesk_platform::can_delete(&file_path(&path)?).map_err(fs_error)?;
        let mut asked = lock(&self.asked);
        if asked.len() >= MAX_ASKED {
            asked.clear();
        }
        asked.insert(path);
        Ok(())
    }

    fn file(&self, handle: u64) -> Result<Arc<File>, FsError> {
        lock(&self.open).get(&handle).cloned().ok_or_else(|| FsError::Other("that file isn't open".into()))
    }
}

/// How long what we know of a drive is taken for how it is.
const DRIVE_FRESH: Duration = Duration::from_secs(10);
/// How long to wait for drives to say how they are, to list them. One that
/// takes longer shows as a plain folder, or as it was.
const A_LOOK: Duration = Duration::from_secs(1);
/// How long to wait for a drive to say how it is now, when we know how it
/// was.
const A_MOMENT: Duration = Duration::from_millis(250);

/// One of this computer's drives.
#[derive(Clone)]
struct Drive {
    root: PathBuf,
    /// It shows another computer: that one's files are not ours to share,
    /// and may well be the files of who is asking.
    shows_computer: bool,
    info: FsInfo,
    /// Its size and what is free of it.
    space: Option<(u64, u64)>,
}

/// This computer's drives by name, as they were when last looked at.
///
/// Looking at one takes as long as it takes to answer: a disk on a network
/// may need a minute to say it is gone. So each is looked at on a thread of
/// its own, and only those who want that very drive wait for it.
struct Drives {
    names: fn() -> Vec<String>,
    look: fn(&str) -> Drive,
    known: Mutex<HashMap<String, Known>>,
    looked: Condvar,
}

#[derive(Default)]
struct Known {
    drive: Option<(Instant, Drive)>,
    looking: bool,
}

static DRIVES: LazyLock<Drives> = LazyLock::new(|| Drives::new(drive_names, look_at_drive));

impl Drives {
    fn new(names: fn() -> Vec<String>, look: fn(&str) -> Drive) -> Self {
        Drives { names, look, known: Mutex::default(), looked: Condvar::new() }
    }

    /// Every drive there is, but for those that show other computers. Those
    /// that didn't answer within `most` are `None`, or as they were.
    fn all(&'static self, most: Duration) -> Vec<(String, Option<Drive>)> {
        let names = (self.names)();
        for name in &names {
            self.look_again(name);
        }
        let until = Instant::now() + most;
        let mut known = lock(&self.known);
        // Letters come and go.
        known.retain(|name, k| k.looking || names.contains(name));
        drop(known);
        let drives = names.into_iter().map(|name| {
            let drive = self.wait(&name, until);
            (name, drive)
        });
        drives.filter(|(_, d)| !d.as_ref().is_some_and(|d| d.shows_computer)).collect()
    }

    /// The drive called `name`.
    fn get(&'static self, name: &str) -> Result<Drive, FsError> {
        let name = (self.names)().into_iter().find(|n| n.eq_ignore_ascii_case(name)).ok_or(FsError::NotFound)?;
        let known = self.look_again(&name);
        let most = if known { A_MOMENT } else { CALL_TIMEOUT / 2 };
        let drive = self.wait(&name, Instant::now() + most);
        let drive = drive.ok_or_else(|| FsError::Other("that drive doesn't answer".into()))?;
        if drive.shows_computer { Err(FsError::NotFound) } else { Ok(drive) }
    }

    /// Has the drive looked at, unless it was lately or is being. Returns
    /// whether it is known how it was.
    fn look_again(&'static self, name: &str) -> bool {
        let mut known = lock(&self.known);
        let k = known.entry(name.to_owned()).or_default();
        let fresh = k.drive.as_ref().is_some_and(|(at, _)| at.elapsed() < DRIVE_FRESH);
        if !fresh && !k.looking {
            k.looking = true;
            let name = name.to_owned();
            spawn("otherdesk-drive-look", move || {
                let drive = (self.look)(&name);
                lock(&self.known).insert(name, Known { drive: Some((Instant::now(), drive)), looking: false });
                self.looked.notify_all();
            });
        }
        k.drive.is_some()
    }

    /// The drive once it was looked at, or as it was if that takes longer
    /// than `until`.
    fn wait(&self, name: &str, until: Instant) -> Option<Drive> {
        let known = lock(&self.known);
        let left = until.saturating_duration_since(Instant::now());
        let looking = |known: &mut HashMap<String, Known>| known.get(name).is_some_and(|k| k.looking);
        let (known, _) = self.looked.wait_timeout_while(known, left, looking).unwrap_or_else(|e| e.into_inner());
        known.get(name)?.drive.as_ref().map(|(_, drive)| drive.clone())
    }
}

fn drive_names() -> Vec<String> {
    #[cfg(windows)]
    {
        otherdesk_platform::drive_letters().into_iter().map(String::from).collect()
    }
    #[cfg(not(windows))]
    {
        vec!["root".to_owned()]
    }
}

fn look_at_drive(name: &str) -> Drive {
    // Written so that Windows takes every name after it as it is: it would
    // look for `notes` when asked for `notes.` otherwise.
    #[cfg(windows)]
    let (root, plain) = (PathBuf::from(format!(r"\\?\{name}:\")), PathBuf::from(format!(r"{name}:\")));
    #[cfg(not(windows))]
    let (root, plain) = (PathBuf::from("/"), PathBuf::from("/"));
    if otherdesk_platform::shows_other_computer(&plain) {
        return Drive { root, shows_computer: true, info: folder(name.to_owned()), space: None };
    }
    let info = drive_info(name.to_owned(), &plain);
    Drive { root, shows_computer: false, info, space: otherdesk_platform::disk_space(&plain) }
}

/// Where `path` (as the protocol writes it) is on this computer. Only
/// inside a drive: the top level and the drives themselves are not files.
fn file_path(path: &str) -> Result<PathBuf, FsError> {
    let mut parts = path.split('/');
    let mut local = DRIVES.get(parts.next().unwrap_or_default())?.root;
    let mut any = false;
    for part in parts {
        let bad = part.is_empty() || part == "." || part == ".." || part.contains(['\\', ':', '\0']);
        if bad {
            return Err(FsError::Other(format!("\"{part}\" isn't a valid name")));
        }
        local.push(part);
        any = true;
    }
    if !any {
        return Err(FsError::Denied);
    }
    if shows_computers(&local) {
        return Err(FsError::NotFound);
    }
    Ok(local)
}

/// [`file_path`], for something to be made there: not under a name that
/// programs here could then not open, or would take for something else.
fn new_path(path: &str) -> Result<PathBuf, FsError> {
    let name = name_of(path);
    if cfg!(windows) && !usable_name(&name) {
        return Err(FsError::Other(format!("Windows can't use the name \"{name}\"")));
    }
    file_path(path)
}

/// Whether Windows takes `name` as it is: it leaves out dots and spaces at
/// the end, and some names are devices, whatever comes after a dot.
fn usable_name(name: &str) -> bool {
    let device = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let numbered = |of: &str| {
        device.strip_prefix(of).is_some_and(|n| n.chars().count() == 1 && n.contains(|c| "123456789¹²³".contains(c)))
    };
    let device = ["CON", "PRN", "AUX", "NUL"].contains(&device.as_str()) || numbered("COM") || numbered("LPT");
    !device && !name.ends_with(['.', ' '])
}

/// How many links leading to links are followed, as in Windows.
const MAX_LINKS: u32 = 63;

/// Whether `path` is where other computers' files are shown on this one,
/// or in there: those are theirs to share, not ours, and two computers that
/// open each other's files would otherwise go round in circles.
///
/// By whatever name or link it is reached: each folder on the way is
/// compared with that one itself. Where a link leads is found out without
/// going there, which could mean asking the other computer.
fn shows_computers(path: &Path) -> bool {
    /// Folders lately found to be fine, for the many requests about what is
    /// in the same one.
    static FINE: Mutex<Option<HashMap<PathBuf, Instant>>> = Mutex::new(None);
    const FINE_FOR: Duration = Duration::from_secs(2);

    let Some(computers) = otherdesk_platform::shown_computers_folder() else { return false };
    // Not there: nothing was ever shown.
    let Some(computers) = otherdesk_platform::file_id(&computers) else { return false };
    let Some(parent) = path.parent() else { return leads_into(path, computers, MAX_LINKS) };
    let fine = lock(&FINE).as_ref().and_then(|f| f.get(parent)).is_some_and(|at| at.elapsed() < FINE_FOR);
    if !fine {
        if leads_into(parent, computers, MAX_LINKS) {
            return true;
        }
        let mut known = lock(&FINE);
        let known = known.get_or_insert_default();
        known.retain(|_, at| at.elapsed() < FINE_FOR);
        known.insert(parent.to_owned(), Instant::now());
    }
    is_way_into(path, computers, MAX_LINKS) == Some(true)
}

/// Whether `path` is the folder `computers`, or in it, or in a computer's
/// drive, following at most `links` links.
fn leads_into(path: &Path, computers: (u32, u64), links: u32) -> bool {
    let mut on_the_way = PathBuf::new();
    for part in path.components() {
        on_the_way.push(part);
        match part {
            Component::Prefix(_) => {}
            Component::RootDir if otherdesk_platform::shows_other_computer(&on_the_way) => return true,
            _ => match is_way_into(&on_the_way, computers, links) {
                Some(true) => return true,
                Some(false) => {}
                // Nothing there, nor after it.
                None => return false,
            },
        }
    }
    false
}

/// [`leads_into`], for `path` itself: the folder it is in is known not to.
/// `None` when there is nothing.
fn is_way_into(path: &Path, computers: (u32, u64), links: u32) -> Option<bool> {
    let own = match fs::symlink_metadata(path) {
        Ok(own) => own,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        // Not for us to look at, though what is in it may be.
        Err(_) => return Some(otherdesk_platform::file_id(path) == Some(computers)),
    };
    if own.is_symlink() {
        if links == 0 || otherdesk_platform::shows_other_computer(path) {
            return Some(true);
        }
        if let Ok(target) = fs::read_link(path) {
            let target = without_dots(&path.parent().unwrap_or(path).join(target));
            return Some(leads_into(&target, computers, links - 1));
        }
    }
    Some(own.is_dir() && otherdesk_platform::file_id(path) == Some(computers))
}

/// `path` with its `..` worked out, as Windows does for links.
fn without_dots(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

fn name_of(path: &str) -> String {
    path.rsplit('/').next().unwrap_or_default().to_owned()
}

fn stat(path: &str) -> Result<FsInfo, FsError> {
    if path.is_empty() {
        return Ok(folder(String::new()));
    }
    if !path.contains('/') {
        return Ok(DRIVES.get(path)?.info);
    }
    look(name_of(path), &file_path(path)?)
}

/// What is at `local`. A link shows as what it points to, marked [`LINK`].
fn look(name: String, local: &Path) -> Result<FsInfo, FsError> {
    Ok(described(name, local, &fs::symlink_metadata(local).map_err(fs_error)?))
}

/// [`look`], given what is at `local` itself.
fn described(name: String, local: &Path, own: &Metadata) -> FsInfo {
    if !own.is_symlink() {
        return info_of(name, own);
    }
    let mut info = match fs::metadata(local) {
        Ok(target) => info_of(name, &target),
        // It points to nothing we can see: the link itself, so that it can
        // still be deleted.
        Err(_) => FsInfo { dir: is_folder_link(own), ..info_of(name, own) },
    };
    info.attributes |= LINK;
    info
}

/// Whether the link `own` is one to a folder: Windows tells them apart, and
/// deletes them differently.
fn is_folder_link(own: &Metadata) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::MetadataExt::file_attributes(own) & 0x10 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = own;
        false
    }
}

/// Deletes a file, an empty folder, or a link: only the link, never what it
/// points to.
fn remove(local: &Path, dir: bool) -> io::Result<()> {
    let own = fs::symlink_metadata(local)?;
    let dir = if own.is_symlink() { is_folder_link(&own) } else { dir };
    if dir { fs::remove_dir(local) } else { fs::remove_file(local) }
}

/// Whether `local` is reached through a link: one of the folders on the way
/// to it is one (or can't be told).
fn through_link(local: &Path) -> bool {
    local.ancestors().skip(1).any(|folder| fs::symlink_metadata(folder).map_or(true, |m| m.is_symlink()))
}

/// A drive as a folder of the top level, with its name.
fn drive_info(name: String, root: &Path) -> FsInfo {
    let info = fs::metadata(root).map(|m| info_of(name.clone(), &m)).unwrap_or_else(|_| folder(name));
    FsInfo { label: otherdesk_platform::drive_label(root), ..info }
}

fn list(path: &str) -> Result<Vec<FsInfo>, FsError> {
    if path.is_empty() {
        // Drives without a disk in them still show, as empty folders.
        let shown = |(name, drive): (String, Option<Drive>)| drive.map_or_else(|| folder(name), |d| d.info);
        return Ok(DRIVES.all(A_LOOK).into_iter().map(shown).collect());
    }
    let dir = if path.contains('/') { file_path(path)? } else { DRIVES.get(path)?.root };
    entries(fs::read_dir(&dir).map_err(fs_error)?)
}

/// What is in a folder, as `found` in it. All of it or an error: whoever
/// copies the folder would take a part for the whole. (And Windows may give
/// the same error for as long as it is asked to go on.)
fn entries(found: impl Iterator<Item = io::Result<fs::DirEntry>>) -> Result<Vec<FsInfo>, FsError> {
    let computers = otherdesk_platform::shown_computers_folder();
    let computers = computers.and_then(|c| Some((c.file_name()?.to_owned(), otherdesk_platform::file_id(&c)?)));
    let mut out = Vec::new();
    for entry in found {
        let entry = entry.map_err(fs_error)?;
        // A name that isn't valid Unicode couldn't be asked for again.
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        let Ok(own) = entry.metadata() else { continue };
        // Where other computers are shown here, or a link that leads there.
        if let Some((folder, id)) = &computers
            && (own.is_symlink() || entry.file_name().eq_ignore_ascii_case(folder))
            && is_way_into(&entry.path(), *id, MAX_LINKS) == Some(true)
        {
            continue;
        }
        out.push(described(name, &entry.path(), &own));
    }
    Ok(out)
}

fn folder(name: String) -> FsInfo {
    FsInfo { name, dir: true, size: 0, attributes: 0x10, created: 0, accessed: 0, modified: 0, label: None }
}

#[cfg(windows)]
fn info_of(name: String, meta: &Metadata) -> FsInfo {
    use std::os::windows::fs::MetadataExt;
    let dir = meta.is_dir();
    FsInfo {
        name,
        dir,
        size: if dir { 0 } else { meta.len() },
        // Set for much else than links, like files OneDrive keeps online.
        attributes: meta.file_attributes() & !LINK,
        created: meta.creation_time(),
        accessed: meta.last_access_time(),
        modified: meta.last_write_time(),
        label: None,
    }
}

#[cfg(not(windows))]
fn info_of(name: String, meta: &Metadata) -> FsInfo {
    let dir = meta.is_dir();
    let time = |t: io::Result<SystemTime>| t.map(filetime).unwrap_or(0);
    let mut attributes = if dir { 0x10 } else { 0x20 };
    if meta.permissions().readonly() {
        attributes |= 0x1;
    }
    if name.starts_with('.') {
        attributes |= 0x2;
    }
    FsInfo {
        name,
        dir,
        size: if dir { 0 } else { meta.len() },
        attributes,
        created: time(meta.created()),
        accessed: time(meta.accessed()),
        modified: time(meta.modified()),
        label: None,
    }
}

const FROM_1601: u64 = 116_444_736_000_000_000;

#[cfg_attr(windows, allow(dead_code))]
fn filetime(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| FROM_1601 + (d.as_nanos() / 100) as u64)
}

fn system_time(filetime: u64) -> SystemTime {
    let since_1970 = filetime.saturating_sub(FROM_1601);
    UNIX_EPOCH + Duration::from_nanos(since_1970.saturating_mul(100))
}

fn set_times(
    path: &std::path::Path,
    created: Option<u64>,
    accessed: Option<u64>,
    modified: Option<u64>,
) -> Result<(), FsError> {
    if created.is_none() && accessed.is_none() && modified.is_none() {
        return Ok(());
    }
    let mut times = fs::FileTimes::new();
    if let Some(t) = accessed {
        times = times.set_accessed(system_time(t));
    }
    if let Some(t) = modified {
        times = times.set_modified(system_time(t));
    }
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
        if let Some(t) = created {
            times = times.set_created(system_time(t));
        }
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        // Folders open only with this flag.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .map_err(fs_error)?
    };
    #[cfg(not(windows))]
    let file = File::open(path).map_err(fs_error)?;
    file.set_times(times).map_err(fs_error)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

fn fs_error(e: io::Error) -> FsError {
    #[cfg(windows)]
    if let Some(code) = e.raw_os_error() {
        match code {
            2 | 3 => return FsError::NotFound,
            5 => return FsError::Denied,
            32 | 33 => return FsError::InUse,
            39 | 112 => return FsError::Full,
            80 | 183 => return FsError::Exists,
            145 => return FsError::NotEmpty,
            267 => return FsError::NotADirectory,
            _ => {}
        }
    }
    match e.kind() {
        io::ErrorKind::NotFound => FsError::NotFound,
        io::ErrorKind::PermissionDenied => FsError::Denied,
        io::ErrorKind::AlreadyExists => FsError::Exists,
        io::ErrorKind::DirectoryNotEmpty => FsError::NotEmpty,
        io::ErrorKind::NotADirectory => FsError::NotADirectory,
        io::ErrorKind::IsADirectory => FsError::IsADirectory,
        io::ErrorKind::StorageFull => FsError::Full,
        _ => FsError::Other(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::tests::{addr, pair, wait_for};
    use crate::{Node, NodeConfig};
    use otherdesk_platform::DriveMounter;

    /// Shows drives nowhere; keeps what it was given, for the test to use.
    #[derive(Default)]
    struct FakeMounter {
        sources: Mutex<Vec<Arc<dyn DriveSource>>>,
        mounted: Arc<AtomicU64>,
    }

    struct FakeDrive(Arc<AtomicU64>);

    impl MountedDrive for FakeDrive {
        fn path(&self) -> String {
            "Z:".into()
        }
    }

    impl Drop for FakeDrive {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl DriveMounter for FakeMounter {
        fn mount(
            &self,
            _label: &str,
            source: Arc<dyn DriveSource>,
        ) -> otherdesk_platform::Result<Box<dyn MountedDrive>> {
            lock(&self.sources).push(source);
            self.mounted.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeDrive(self.mounted.clone())))
        }

        fn show(&self, _path: &str) -> otherdesk_platform::Result<()> {
            Ok(())
        }
    }

    fn node(home: &std::path::Path, name: &str, mounter: Option<Arc<FakeMounter>>) -> Node {
        let config = NodeConfig {
            name: name.into(),
            home: home.to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: None,
            desktops: None,
            mounter: mounter.map(|m| m as Arc<dyn DriveMounter>),
            updater: None,
        };
        Node::start(config, |_| {}).unwrap()
    }

    fn drive_of(n: &Node, other: &Node) -> Option<DriveState> {
        n.snapshot().computers.into_iter().find(|c| c.id == other.id()).and_then(|c| c.drive)
    }

    fn share_drives(n: &Node, on: bool) {
        let mut s = n.settings();
        s.share_drives = on;
        n.set_settings(s).unwrap();
    }

    /// A folder here as the protocol names it: `C/Users/...`.
    fn wire(path: &std::path::Path) -> String {
        let path = path.canonicalize().unwrap().to_str().unwrap().to_owned();
        #[cfg(windows)]
        {
            let path = path.trim_start_matches(r"\\?\");
            path.replacen(":\\", "/", 1).replace('\\', "/")
        }
        #[cfg(not(windows))]
        format!("root{path}")
    }

    fn names(source: &dyn DriveSource, path: &str) -> Vec<String> {
        match source.call(FsOp::List { path: path.into() }, &[]).unwrap().0 {
            FsOk::List(list) => {
                let mut names: Vec<String> = list.into_iter().map(|i| i.name).collect();
                names.sort();
                names
            }
            other => panic!("not a listing: {other:?}"),
        }
    }

    #[test]
    fn a_paired_computer_opens_the_drives_it_was_let_into() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mounter = Arc::new(FakeMounter::default());
        let a = node(ha.path(), "desk-a", Some(mounter.clone()));
        let b = node(hb.path(), "desk-b", None);
        pair(&a, &b);

        // Off until B's person turns it on.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(drive_of(&a, &b), None);
        share_drives(&b, true);
        wait_for("B's drives to show on A", || drive_of(&a, &b) == Some(DriveState::Ready("Z:".into())));
        assert_eq!(a.snapshot().computers[0].drive, Some(DriveState::Ready("Z:".into())));
        let source = lock(&mounter.sources)[0].clone();
        assert!(!names(&*source, "").is_empty(), "the top level lists the drives");
        wait_for("B to see A looking", || b.snapshot().browsed_by == ["desk-a"]);

        let dir = tempfile::tempdir().unwrap();
        let root = wire(dir.path());
        std::fs::write(dir.path().join("hello.txt"), b"hello").unwrap();
        assert_eq!(names(&*source, &root), ["hello.txt"]);

        // Reading.
        let (FsOk::Opened { handle, info }, _) =
            source.call(FsOp::Open { path: format!("{root}/hello.txt"), write: false, create: false }, &[]).unwrap()
        else {
            panic!("not opened")
        };
        assert_eq!(info.size, 5);
        let (ok, data) = source.call(FsOp::Read { handle, offset: 1, len: 100 }, &[]).unwrap();
        assert_eq!((ok, data.as_slice()), (FsOk::Data { len: 4 }, &b"ello"[..]));
        source.call(FsOp::Close { handle }, &[]).unwrap();

        // Making a file and writing it.
        let new = format!("{root}/new.txt");
        let (FsOk::Opened { handle, .. }, _) =
            source.call(FsOp::Open { path: new.clone(), write: true, create: true }, &[]).unwrap()
        else {
            panic!("not created")
        };
        let write = |offset, data: &[u8], within| {
            let op = FsOp::Write { handle, offset, len: data.len() as u32, within };
            source.call(op, data).unwrap()
        };
        write(Some(0), b"abcdef", false);
        write(None, b"gh", false);
        // Within the file only: two of the four bytes fit.
        let (FsOk::Written { len, info }, _) = write(Some(6), b"XYZW", true) else { panic!() };
        assert_eq!((len, info.size), (2, 8));
        source.call(FsOp::Close { handle }, &[]).unwrap();
        assert_eq!(std::fs::read(dir.path().join("new.txt")).unwrap(), b"abcdefXY");
        let again = source.call(FsOp::Open { path: new.clone(), write: true, create: true }, &[]);
        assert_eq!(again.unwrap_err(), FsError::Exists);

        // Folders, renaming and deleting.
        source.call(FsOp::MakeDir { path: format!("{root}/sub") }, &[]).unwrap();
        let moved = format!("{root}/sub/moved.txt");
        source.call(FsOp::Rename { from: new.clone(), to: moved.clone(), replace: false }, &[]).unwrap();
        let clash = FsOp::Rename { from: moved.clone(), to: format!("{root}/hello.txt"), replace: false };
        assert_eq!(source.call(clash, &[]).unwrap_err(), FsError::Exists);
        assert_eq!(names(&*source, &format!("{root}/sub")), ["moved.txt"]);
        let not_empty = source.call(FsOp::Delete { path: format!("{root}/sub"), dir: true }, &[]);
        assert_eq!(not_empty.unwrap_err(), FsError::NotEmpty);
        source.call(FsOp::Delete { path: moved, dir: false }, &[]).unwrap();
        source.call(FsOp::Delete { path: format!("{root}/sub"), dir: true }, &[]).unwrap();
        assert_eq!(names(&*source, &root), ["hello.txt"]);
        let gone = source.call(FsOp::Stat { path: new }, &[]);
        assert_eq!(gone.unwrap_err(), FsError::NotFound);
        assert!(matches!(source.call(FsOp::Space, &[]).unwrap().0, FsOk::Space { total, .. } if total > 0));

        // Turned off there: gone from here, and the connection with it.
        share_drives(&b, false);
        wait_for("B's drives to leave A", || drive_of(&a, &b).is_none());
        assert_eq!(mounter.mounted.load(Ordering::SeqCst), 0);
        assert!(source.call(FsOp::Ping, &[]).is_err());
        wait_for("B to stop seeing A", || b.snapshot().browsed_by.is_empty());
    }

    #[test]
    fn drives_come_back_when_the_connection_does() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mounter = Arc::new(FakeMounter::default());
        let a = node(ha.path(), "desk-a", Some(mounter.clone()));
        let b = node(hb.path(), "desk-b", None);
        share_drives(&b, true);
        pair(&a, &b);
        wait_for("B's drives to show on A", || matches!(drive_of(&a, &b), Some(DriveState::Ready(_))));

        // A reconnect: B restarts.
        b.shutdown();
        wait_for("B's drives to leave A", || drive_of(&a, &b).is_none());
        assert_eq!(mounter.mounted.load(Ordering::SeqCst), 0);
        drop(b);
        let b = node(hb.path(), "desk-b", None);
        a.pair_address(addr(&b));
        wait_for("B's drives to come back", || matches!(drive_of(&a, &b), Some(DriveState::Ready(_))));
        assert_eq!(mounter.mounted.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn drives_come_back_when_only_their_connection_closes() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mounter = Arc::new(FakeMounter::default());
        let a = node(ha.path(), "desk-a", Some(mounter.clone()));
        let b = node(hb.path(), "desk-b", None);
        share_drives(&b, true);
        pair(&a, &b);
        let ready = || drive_of(&a, &b) == Some(DriveState::Ready("Z:".into()));
        wait_for("B's drives to show on A", ready);
        let source = lock(&mounter.sources)[0].clone();
        assert!(source.call(FsOp::Ping, &[]).is_ok());

        // As when the network drops it, or the other computer does.
        source.close();
        assert!(source.call(FsOp::Ping, &[]).is_err());
        wait_for("A to notice", || !ready() || lock(&mounter.sources).len() > 1);
        wait_for("B's drives to come back", || ready() && lock(&mounter.sources).len() > 1);
        assert_eq!(mounter.mounted.load(Ordering::SeqCst), 1, "in place of the ones that went");
        let source = lock(&mounter.sources)[1].clone();
        assert!(source.call(FsOp::Ping, &[]).is_ok());
    }

    #[test]
    fn closing_ends_calls_that_wait() {
        // A computer that takes requests and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(ha.path(), "desk-a", None), node(hb.path(), "desk-b", None));
        let tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let theirs = b.0.clone();
        let other = std::thread::spawn(move || secure::accept(listener.accept().unwrap().0, &theirs.me).unwrap());
        let ch = secure::connect(tcp, &a.0.me).unwrap();
        let _other = other.join().unwrap();
        let client = DriveClient::over(ch).unwrap();
        let waiting = client.clone();
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || drop(done.send(waiting.call(FsOp::Ping, &[]))));
        while lock(&client.shared.replies).is_empty() {
            std::thread::yield_now();
        }
        client.close();
        let answer = result.recv_timeout(Duration::from_secs(5)).expect("not to wait for the answer");
        assert!(matches!(answer, Err(FsError::Other(_))));
    }

    /// Two ends of a connection for drives: ours, and the other computer's.
    fn connected() -> (Channel, Channel) {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(ha.path(), "desk-a", None), node(hb.path(), "desk-b", None));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let theirs = b.0.clone();
        let other = std::thread::spawn(move || secure::accept(listener.accept().unwrap().0, &theirs.me).unwrap());
        let ours = secure::connect(tcp, &a.0.me).unwrap();
        (ours, other.join().unwrap())
    }

    /// Requests that all wait, until `go` is dropped, for a disk that
    /// doesn't answer: how many started, to look at.
    struct Stuck {
        started: Arc<AtomicU64>,
        allowed: Arc<AtomicBool>,
        go: mpsc::Sender<()>,
        serving: std::thread::JoinHandle<()>,
        ch: Channel,
    }

    impl Stuck {
        fn new() -> Self {
            let (ch, theirs) = connected();
            let (go, wait) = mpsc::channel::<()>();
            let wait = Mutex::new(wait);
            let (started, allowed) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(true)));
            let (count, may) = (started.clone(), allowed.clone());
            let serving = std::thread::spawn(move || {
                answer(
                    theirs,
                    move || may.load(Ordering::SeqCst),
                    move |op, _| {
                        if op != FsOp::Ping {
                            count.fetch_add(1, Ordering::SeqCst);
                            let _ = lock(&wait).recv();
                        }
                        Ok((FsOk::Done, Vec::new()))
                    },
                );
            });
            Stuck { started, allowed, go, serving, ch }
        }

        fn ask(&mut self, id: u64, op: FsOp) {
            write_fs_request(&mut self.ch.writer, &FsRequest { id, op }, &[]).unwrap();
        }

        /// Asks for more than are answered at once.
        fn fill(&mut self) {
            for id in 0..WORKERS as u64 + 5 {
                self.ask(id, FsOp::Delete { path: "C/x".into(), dir: false });
            }
            wait_for("all workers to be busy", || self.started.load(Ordering::SeqCst) == WORKERS as u64);
        }

        /// How many ran in the end, once the disk answers again.
        fn ran(self) -> u64 {
            drop(self.go);
            // More of them would have by now.
            std::thread::sleep(Duration::from_millis(300));
            self.started.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn what_waits_is_not_done_once_the_connection_is_over() {
        let mut stuck = Stuck::new();
        stuck.fill();
        let _ = stuck.ch.reader.tcp().shutdown(std::net::Shutdown::Both);
        wait_for("the end of it", || stuck.serving.is_finished());
        assert_eq!(stuck.ran(), WORKERS as u64, "the other computer was told the rest failed");
    }

    #[test]
    fn what_waits_is_not_done_once_it_is_no_longer_allowed() {
        let mut stuck = Stuck::new();
        stuck.fill();
        stuck.allowed.store(false, Ordering::SeqCst);
        assert_eq!(stuck.ran(), WORKERS as u64);
    }

    #[test]
    fn a_disk_that_does_not_answer_keeps_no_ping_waiting() {
        let mut stuck = Stuck::new();
        stuck.fill();
        stuck.ask(99, FsOp::Ping);
        let _ = stuck.ch.reader.tcp().set_read_timeout(Some(Duration::from_secs(5)));
        let (reply, _) = read_fs_reply(&mut stuck.ch.reader).expect("an answer to the ping");
        assert_eq!(reply, FsReply { id: 99, result: Ok(FsOk::Done) });
        stuck.ran();
    }

    #[test]
    fn a_folder_that_stops_half_way_is_not_shown_as_whole() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"a").unwrap();
        let read = || fs::read_dir(dir.path()).unwrap();
        assert_eq!(entries(read()).unwrap().len(), 1);
        let broken = read().chain([Err(io::Error::other("the disk went away"))]);
        assert!(matches!(entries(broken), Err(FsError::Other(_))));
    }

    #[cfg(windows)]
    #[test]
    fn a_read_only_file_is_not_replaced_by_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let (new, kept) = (dir.path().join("new.txt"), dir.path().join("kept.txt"));
        fs::write(&new, b"new").unwrap();
        fs::write(&kept, b"kept").unwrap();
        otherdesk_platform::set_attributes(&kept, 0x1).unwrap();
        let root = wire(dir.path());
        let rename = FsOp::Rename { from: format!("{root}/new.txt"), to: format!("{root}/kept.txt"), replace: true };
        let answer = Local::default().run(rename, &[]);
        let after = fs::read(&kept).unwrap();
        otherdesk_platform::set_attributes(&kept, 0x80).unwrap();
        assert_eq!((answer.err(), after.as_slice()), (Some(FsError::Denied), &b"kept"[..]));
    }

    #[test]
    fn a_folder_too_large_to_send_is_an_error() {
        let name = "n".repeat(1 << 20);
        let entries = (0..70).map(|_| folder(name.clone())).collect();
        let mut sent = Vec::new();
        reply(&mut sent, 7, Ok((FsOk::List(entries), Vec::new()))).unwrap();
        reply(&mut sent, 8, Ok((FsOk::Done, Vec::new()))).unwrap();
        let mut sent = &sent[..];
        let (refused, _) = read_fs_reply(&mut sent).unwrap();
        assert!(matches!(refused, FsReply { id: 7, result: Err(FsError::Other(_)) }));
        assert_eq!(read_fs_reply(&mut sent).unwrap().0, FsReply { id: 8, result: Ok(FsOk::Done) });
    }

    #[test]
    fn only_paired_computers_that_were_let_in_open_drives() {
        let (ha, hb, hc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a", None);
        let b = node(hb.path(), "desk-b", None);
        let c = node(hc.path(), "desk-c", None);
        pair(&a, &c);
        let refused = |from: &Node| {
            let tcp = TcpStream::connect(addr(&a)).unwrap();
            let mut ch = secure::connect(tcp, &from.0.me).unwrap();
            write_message(&mut ch.writer, &Message::OpenDrives).unwrap();
            assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
            match read_message(&mut ch.reader).unwrap() {
                Message::DrivesError(e) => e,
                other => panic!("let in: {other:?}"),
            }
        };
        // Paired, but A doesn't share its drives.
        assert!(refused(&c).contains("doesn't let"));
        // Shared, but B isn't paired.
        share_drives(&a, true);
        assert!(refused(&b).contains("isn't paired"));
        // And C, paired and let in, is.
        let client = DriveClient::connect(&c.0, a.id()).unwrap();
        assert!(client.call(FsOp::Ping, &[]).is_ok());
    }

    /// Through the real drive, the way programs use it: needs WinFsp.
    /// `cargo test -p otherdesk-core real_drive -- --ignored --nocapture`;
    /// with `OTHERDESK_HOLD_SECS=300` the drive stays up that long after,
    /// to look at in Explorer.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs WinFsp installed"]
    fn real_drive() {
        use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
        let mounter = otherdesk_platform::system_drive_mounter().expect("a Windows mounter");
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let config = |home: &std::path::Path, name: &str, mounter| NodeConfig {
            name: name.into(),
            home: home.to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: None,
            desktops: None,
            mounter,
            updater: None,
        };
        let a = Node::start(config(ha.path(), "LOOKS", Some(mounter)), |_| {}).unwrap();
        let b = Node::start(config(hb.path(), "SHARES", None), |_| {}).unwrap();
        share_drives(&b, true);
        pair(&a, &b);
        wait_for("the drive", || drive_of(&a, &b).is_some_and(|d| d != DriveState::Opening));
        let letter = match drive_of(&a, &b) {
            Some(DriveState::Ready(path)) => path,
            other => panic!("no drive: {other:?}"),
        };
        println!("mounted at {letter}");

        let top: Vec<String> = fs::read_dir(format!("{letter}\\"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        println!("top level: {top:?}");
        assert!(top.iter().any(|n| n == "C"), "C is there");

        let dir = tempfile::tempdir().unwrap();
        let there = |name: &str| dir.path().join(name);
        let remote_dir = PathBuf::from(format!("{letter}\\{}", wire(dir.path()).replace('/', "\\")));
        let here = |name: &str| remote_dir.join(name);
        println!("working in {}", remote_dir.display());

        // Reading what is there.
        fs::write(there("hello.txt"), b"hello from there").unwrap();
        assert_eq!(fs::read(here("hello.txt")).unwrap(), b"hello from there");
        assert_eq!(fs::metadata(here("hello.txt")).unwrap().len(), 16);
        let names: Vec<_> = fs::read_dir(&remote_dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["hello.txt"]);

        // Writing a big file, then parts of it.
        let big: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        fs::write(here("big.bin"), &big).unwrap();
        assert!(fs::read(there("big.bin")).unwrap() == big, "written whole");
        assert!(fs::read(here("big.bin")).unwrap() == big, "read back whole");
        {
            let mut f = OpenOptions::new().read(true).write(true).open(here("big.bin")).unwrap();
            f.seek(SeekFrom::Start(1_000_000)).unwrap();
            f.write_all(b"PATCH").unwrap();
            f.seek(SeekFrom::Start(999_998)).unwrap();
            let mut got = [0u8; 9];
            f.read_exact(&mut got).unwrap();
            assert_eq!(&got[2..7], b"PATCH");
            f.set_len(1_000_005).unwrap();
        }
        let local = fs::read(there("big.bin")).unwrap();
        assert_eq!(local.len(), 1_000_005);
        assert_eq!(&local[1_000_000..], b"PATCH");
        let mut log = OpenOptions::new().append(true).create(true).open(here("log.txt")).unwrap();
        log.write_all(b"one\n").unwrap();
        log.write_all(b"two\n").unwrap();
        drop(log);
        assert_eq!(fs::read(there("log.txt")).unwrap(), b"one\ntwo\n");

        // Copying in, as Explorer does (CopyFileEx).
        let src = tempfile::NamedTempFile::new().unwrap();
        fs::write(src.path(), b"copied").unwrap();
        fs::copy(src.path(), here("copied.txt")).unwrap();
        assert_eq!(fs::read(there("copied.txt")).unwrap(), b"copied");

        // Folders, renaming, deleting.
        fs::create_dir(here("sub")).unwrap();
        fs::rename(here("copied.txt"), here("sub\\moved.txt")).unwrap();
        assert!(there("sub").join("moved.txt").exists());
        assert!(!there("copied.txt").exists());
        fs::rename(here("hello.txt"), here("Hello.TXT")).unwrap();
        assert_eq!(
            fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.unwrap().file_name().into_string().ok())
                .find(|n| n.eq_ignore_ascii_case("hello.txt")),
            Some("Hello.TXT".into()),
        );
        assert!(fs::remove_dir(here("sub")).is_err(), "not empty");
        fs::remove_file(here("sub\\moved.txt")).unwrap();
        fs::remove_dir(here("sub")).unwrap();
        assert!(!there("sub").exists());
        let mut readonly = fs::metadata(here("log.txt")).unwrap().permissions();
        readonly.set_readonly(true);
        fs::set_permissions(here("log.txt"), readonly).unwrap();
        assert!(fs::metadata(there("log.txt")).unwrap().permissions().readonly());
        assert!(fs::write(here("log.txt"), b"no").is_err(), "read-only stays read-only");

        // Renamed while others have it open: they go on with it, and not
        // with what takes its old name.
        {
            use std::os::windows::fs::OpenOptionsExt;
            const DELETE: u32 = 0x0001_0000;
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            fs::write(here("first.txt"), b"first").unwrap();
            let mut reading = File::open(here("first.txt")).unwrap();
            let deleting = OpenOptions::new()
                .access_mode(DELETE)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .open(here("first.txt"))
                .unwrap();
            fs::rename(here("first.txt"), here("renamed.txt")).unwrap();
            fs::write(here("first.txt"), b"another").unwrap();
            let mut got = String::new();
            reading.read_to_string(&mut got).unwrap();
            assert_eq!(got, "first");
            drop((reading, deleting));
            wait_for("the renamed one to go", || !there("renamed.txt").exists());
            assert_eq!(fs::read(there("first.txt")).unwrap(), b"another");
        }

        // Changes there show up here.
        fs::write(there("later.txt"), b"new").unwrap();
        std::thread::sleep(Duration::from_millis(3500));
        assert!(here("later.txt").exists(), "a file made there shows up");
        fs::remove_file(there("later.txt")).unwrap();
        std::thread::sleep(Duration::from_millis(3500));
        assert!(!here("later.txt").exists(), "and goes away");

        if let Some(secs) = std::env::var("OTHERDESK_HOLD_SECS").ok().and_then(|s| s.parse().ok()) {
            println!("holding {letter} for {secs} s; files in {}", remote_dir.display());
            std::thread::sleep(Duration::from_secs(secs));
        }
        let mut readonly = fs::metadata(there("log.txt")).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        readonly.set_readonly(false);
        fs::set_permissions(there("log.txt"), readonly).unwrap();

        share_drives(&b, false);
        wait_for("the drive to go", || drive_of(&a, &b).is_none());
        let gone = std::path::Path::new(&letter);
        // Shown in a folder, an empty one stays while the two are paired,
        // for its entry next to This PC to open.
        assert!(fs::read_dir(gone).map_or(true, |mut d| d.next().is_none()), "{letter} is empty");
        assert!(!otherdesk_platform::shows_other_computer(gone), "{letter} is unmounted");
        // It takes nothing, and the drive comes back in its place.
        assert!(fs::create_dir_all(gone.join("C").join("backup")).is_err(), "made on this computer");
        assert!(fs::write(gone.join("backup.txt"), b"lost").is_err(), "written on this computer");
        share_drives(&b, true);
        wait_for("the drive to be back", || drive_of(&a, &b) == Some(DriveState::Ready(letter.clone())));
        share_drives(&b, false);
        wait_for("the drive to go again", || drive_of(&a, &b).is_none());

        // Unpaired, nothing is left of it.
        a.unpair(b.id()).unwrap();
        wait_for("the folder to go", || !gone.exists());
    }

    /// A link of each kind to a folder or file outside `dir`, with
    /// something in it that must live on: `(link, kept)`. Kinds this
    /// computer may not make (symlinks need a right) are left out.
    #[cfg(windows)]
    fn links(dir: &std::path::Path, outside: &std::path::Path) -> Vec<(PathBuf, PathBuf)> {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let mut made = Vec::new();
        let target = |name: &str| {
            let folder = outside.join(name);
            fs::create_dir_all(folder.join("sub")).unwrap();
            fs::write(folder.join("sub").join("deep.txt"), b"deep").unwrap();
            fs::write(folder.join("keep.txt"), b"keep").unwrap();
            folder
        };
        let folder = target("by-junction");
        let link = dir.join("junction");
        let out = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&folder).output();
        assert!(out.unwrap().status.success(), "a junction");
        made.push((link, folder.join("sub").join("deep.txt")));
        let folder = target("by-symlink");
        match symlink_dir(&folder, dir.join("symlink")) {
            Ok(()) => made.push((dir.join("symlink"), folder.join("sub").join("deep.txt"))),
            Err(e) => eprintln!("no folder symlink to test with: {e}"),
        }
        let file = outside.join("file.txt");
        fs::write(&file, b"a file").unwrap();
        match symlink_file(&file, dir.join("link.txt")) {
            Ok(()) => made.push((dir.join("link.txt"), file)),
            Err(e) => eprintln!("no file symlink to test with: {e}"),
        }
        made
    }

    /// Deletes a folder as a file manager on the other computer does: what
    /// is in it first. One that `minds_links` takes a link away without
    /// looking into it; Otherdesk up to 0.6.2 showed them as plain folders.
    #[cfg(windows)]
    fn delete_all(local: &Local, path: &str, minds_links: bool) -> Result<(), FsError> {
        let (FsOk::List(entries), _) = local.run(FsOp::List { path: path.into() }, &[])? else { panic!() };
        let mut failed = None;
        for e in entries {
            let child = format!("{path}/{}", e.name);
            let into = e.dir && !(minds_links && e.attributes & 0x400 != 0);
            let gone = if into {
                delete_all(local, &child, minds_links)
            } else {
                local.run(FsOp::Delete { path: child, dir: e.dir }, &[]).map(|_| ())
            };
            failed = gone.err().or(failed);
        }
        match failed {
            Some(e) => Err(e),
            None => local.run(FsOp::Delete { path: path.into(), dir: true }, &[]).map(|_| ()),
        }
    }

    #[cfg(windows)]
    #[test]
    fn deleting_a_folder_leaves_what_its_links_point_to() {
        for minds_links in [true, false] {
            let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let doomed = dir.path().join("doomed");
            fs::create_dir_all(doomed.join("plain")).unwrap();
            fs::write(doomed.join("plain").join("a.txt"), b"a").unwrap();
            let links = links(&doomed, outside.path());
            let path = wire(&doomed);
            let gone = delete_all(&Local::default(), &path, minds_links);
            for (link, kept) in &links {
                assert!(kept.exists(), "{} was deleted through {}", kept.display(), link.display());
            }
            // One that knows links takes the whole folder; one that doesn't
            // is told no.
            assert_eq!(gone.is_ok(), minds_links, "{gone:?}");
            assert_eq!(doomed.exists(), !minds_links);
        }
    }

    #[cfg(windows)]
    #[test]
    fn links_are_shown_followed_and_deleted_as_links() {
        let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let local = Local::default();
        let ask = |op| local.run(op, &[]).map(|(ok, _)| ok);
        for (link, kept) in links(dir.path(), outside.path()) {
            let name = link.file_name().unwrap().to_str().unwrap();
            let path = format!("{}/{name}", wire(dir.path()));
            let folder = kept.ends_with("deep.txt");
            let Ok(FsOk::Info(info)) = ask(FsOp::Stat { path: path.clone() }) else { panic!() };
            assert_eq!((info.dir, info.attributes & 0x410), (folder, if folder { 0x410 } else { 0x400 }), "{name}");
            let Ok(FsOk::List(all)) = ask(FsOp::List { path: wire(dir.path()) }) else { panic!() };
            assert_eq!(all.iter().find(|e| e.name == name), Some(&info), "listed as looked at");

            if folder {
                // In the link: only when the other computer asked first.
                let inside = format!("{path}/sub/deep.txt");
                assert!(matches!(ask(FsOp::Stat { path: inside.clone() }), Ok(FsOk::Info(_))));
                let delete = FsOp::Delete { path: inside.clone(), dir: false };
                assert_eq!(ask(delete.clone()), Err(FsError::Denied));
                assert!(kept.exists());
                let question = FsOp::Rename { from: inside.clone(), to: inside.clone(), replace: false };
                assert_eq!(ask(question), Ok(FsOk::Done));
                assert!(kept.exists(), "only asked");
                assert_eq!(ask(delete), Ok(FsOk::Done));
                assert!(!kept.exists());
                // Pointing to nothing, it is still there to delete.
                fs::remove_dir_all(kept.ancestors().nth(2).unwrap()).unwrap();
                let Ok(FsOk::Info(info)) = ask(FsOp::Stat { path: path.clone() }) else { panic!() };
                assert_eq!((info.dir, info.attributes & 0x410), (true, 0x410), "{name}");
            }
            // Whatever it is said to be.
            assert_eq!(ask(FsOp::Delete { path, dir: !folder }), Ok(FsOk::Done), "{name}");
            assert!(fs::symlink_metadata(&link).is_err(), "{name} is gone");
        }
    }

    /// The same through a real drive, by the ways programs delete folders.
    /// `cargo test -p otherdesk-core real_drive_links -- --ignored --nocapture`,
    /// with `LOCALAPPDATA` a temporary folder.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs WinFsp installed"]
    fn real_drive_links() {
        let source: Arc<dyn DriveSource> = Arc::new(Here(Local::default()));
        let drive = otherdesk_platform::system_drive_mounter().unwrap().mount("LINKS-TEST", source).unwrap();
        println!("mounted at {}", drive.path());
        let run = |program: &str, args: &[&str]| {
            let out = std::process::Command::new(program).args(args).output().unwrap();
            println!(
                "{program} {args:?}: {} {}{}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };
        // One file in a link, deleted on purpose, as on this computer.
        let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _links = links(dir.path(), outside.path());
        if let Some(secs) = std::env::var("OTHERDESK_HOLD_SECS").ok().and_then(|s| s.parse().ok()) {
            println!("holding {} for {secs} s", dir.path().display());
            std::thread::sleep(Duration::from_secs(secs));
        }
        let there = format!("{}\\{}", drive.path(), wire(dir.path()).replace('/', "\\"));
        let kept = outside.path().join("by-junction");
        fs::remove_file(PathBuf::from(&there).join("junction").join("keep.txt")).unwrap();
        assert!(!kept.join("keep.txt").exists() && kept.join("sub").exists());
        // The link by itself.
        fs::remove_dir(PathBuf::from(&there).join("junction")).unwrap();
        assert!(!dir.path().join("junction").exists() && kept.join("sub").join("deep.txt").exists());

        for way in ["std", "cmd", "powershell", "dotnet", "explorer"] {
            let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let doomed = dir.path().join("doomed");
            fs::create_dir_all(&doomed).unwrap();
            let links = links(&doomed, outside.path());
            let there = format!("{}\\{}", drive.path(), wire(&doomed).replace('/', "\\"));
            // Looking through the links works.
            for (link, kept) in &links {
                let shown = PathBuf::from(&there).join(link.file_name().unwrap());
                if kept.ends_with("deep.txt") {
                    let names: Vec<_> = fs::read_dir(&shown).unwrap().map(|e| e.unwrap().file_name()).collect();
                    assert_eq!(names, ["keep.txt", "sub"], "in {}", shown.display());
                    assert_eq!(fs::read(shown.join("sub").join("deep.txt")).unwrap(), b"deep");
                } else {
                    assert_eq!(fs::read(&shown).unwrap(), b"a file");
                }
            }
            match way {
                "std" => println!("std: {:?}", fs::remove_dir_all(&there)),
                "cmd" => run("cmd", &["/c", "rd", "/s", "/q", &there]),
                "powershell" => {
                    let script = format!("Remove-Item -LiteralPath '{there}' -Recurse -Force");
                    run("powershell", &["-NoProfile", "-Command", &script]);
                }
                "dotnet" => {
                    let script = format!("[IO.Directory]::Delete('{there}', $true)");
                    run("powershell", &["-NoProfile", "-Command", &script]);
                }
                _ => {
                    // What Explorer deletes with, without its questions.
                    let script = format!(
                        "Add-Type -AssemblyName Microsoft.VisualBasic; \
                         [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory('{there}', 'OnlyErrorDialogs', 'DeletePermanently')"
                    );
                    run("powershell", &["-NoProfile", "-Command", &script]);
                }
            }
            for (link, kept) in &links {
                assert!(kept.exists(), "{way}: {} was deleted through {}", kept.display(), link.display());
            }
            assert!(!doomed.exists(), "{way}: the folder itself is gone");
        }
        drop(drive);
        otherdesk_platform::system_drive_mounter().unwrap().forget("LINKS-TEST");
    }

    /// This computer's files as if another's.
    #[cfg(windows)]
    struct Here(Local);

    #[cfg(windows)]
    impl DriveSource for Here {
        fn call(&self, op: FsOp, data: &[u8]) -> Result<(FsOk, Vec<u8>), FsError> {
            self.0.run(op, data)
        }
    }

    #[test]
    fn paths_stay_inside_a_drive() {
        let drive = &drive_names().into_iter().find(|n| n == "C" || n == "root").unwrap();
        assert_eq!(file_path(drive), Err(FsError::Denied));
        assert_eq!(file_path(""), Err(FsError::NotFound));
        assert!(matches!(file_path(&format!("{drive}/..")), Err(FsError::Other(_))));
        assert!(matches!(file_path(&format!("{drive}/a/../../b")), Err(FsError::Other(_))));
        assert!(matches!(file_path(&format!("{drive}/a:stream")), Err(FsError::Other(_))));
        assert!(matches!(file_path(&format!("{drive}/a\\b")), Err(FsError::Other(_))));
        assert!(matches!(file_path(&format!("{drive}//b")), Err(FsError::Other(_))));
        assert!(file_path(&format!("{drive}/Users/ana")).unwrap().ends_with("ana"));
    }

    /// A drive that takes forever to answer, and one that doesn't.
    fn look_at_test_drive(name: &str) -> Drive {
        if name == "N" {
            std::thread::sleep(Duration::from_secs(600));
        }
        Drive { root: PathBuf::from(name), shows_computer: name == "O", info: folder(name.into()), space: None }
    }

    #[test]
    fn a_drive_that_does_not_answer_keeps_nobody_else_waiting() {
        static TEST: LazyLock<Drives> =
            LazyLock::new(|| Drives::new(|| ["C", "N", "O"].map(String::from).into(), look_at_test_drive));
        let started = Instant::now();
        std::thread::spawn(|| TEST.get("N"));
        assert_eq!(TEST.get("c").unwrap().root, PathBuf::from("C"));
        assert_eq!(TEST.get("O").err(), Some(FsError::NotFound), "shows another computer");
        assert_eq!(TEST.get("X").err(), Some(FsError::NotFound));
        let all = TEST.all(Duration::from_millis(100));
        let all: Vec<_> = all.iter().map(|(name, d)| (name.as_str(), d.is_some())).collect();
        assert_eq!(all, [("C", true), ("N", false)]);
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn names_windows_changes_are_not_made() {
        for good in ["notes.txt", ".hidden", "a b", "console", "com10", "COM", "nul_", "lpt0", "olá"] {
            assert!(usable_name(good), "{good}");
        }
        for bad in ["notes.", "notes ", "nul", "NUL.txt", "con .txt", "Com1", "lpt9.a.b", "...", "com²"] {
            assert!(!usable_name(bad), "{bad}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn names_mean_exactly_what_they_say() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("notes"), b"plain").unwrap();
        let local = Local::default();
        let root = wire(dir.path());
        for other in ["notes.", "notes ", "notes. ."] {
            let path = format!("{root}/{other}");
            assert_eq!(local.run(FsOp::Stat { path: path.clone() }, &[]).unwrap_err(), FsError::NotFound, "{other:?}");
            let delete = FsOp::Delete { path: path.clone(), dir: false };
            assert_eq!(local.run(delete, &[]).unwrap_err(), FsError::NotFound, "{other:?}");
            for make in [FsOp::MakeDir { path: path.clone() }, FsOp::Open { path, write: true, create: true }] {
                assert!(matches!(local.run(make, &[]), Err(FsError::Other(_))), "{other:?}");
            }
        }
        // One there already, made by a program that can: it, not the other.
        let exact = PathBuf::from(format!("{}\\notes.", dir.path().canonicalize().unwrap().display()));
        fs::write(&exact, b"dotted!").unwrap();
        let (FsOk::Info(info), _) = local.run(FsOp::Stat { path: format!("{root}/notes.") }, &[]).unwrap() else {
            panic!()
        };
        assert_eq!((info.name.as_str(), info.size), ("notes.", 7));
        local.run(FsOp::Delete { path: format!("{root}/notes."), dir: false }, &[]).unwrap();
        assert!(!exact.exists());
        assert_eq!(fs::read(dir.path().join("notes")).unwrap(), b"plain");
    }

    #[cfg(windows)]
    #[test]
    fn no_way_leads_to_where_computers_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        // As if other computers were shown in here.
        let otherdesk = dir.path().join("Otherdesk folder");
        let computers = otherdesk.join("Computers");
        fs::create_dir_all(computers.join("desk-b").join("C")).unwrap();
        let id = otherdesk_platform::file_id(&computers).unwrap();
        let junction = |name: &str, to: &Path| {
            let link = dir.path().join(name);
            let out = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(to).output();
            assert!(out.unwrap().status.success(), "a junction");
            link
        };
        let straight = junction("straight", &computers);
        let above = junction("above", &otherdesk);
        let within = junction("within", &computers.join("desk-b").join("C"));
        let twice = junction("twice", &within);
        let elsewhere = junction("elsewhere", dir.path());
        let into = |path: &Path| leads_into(path, id, MAX_LINKS);
        for way in [&computers, &computers.join("desk-b"), &straight, &straight.join("desk-b"), &within, &twice] {
            assert!(into(way), "{}", way.display());
        }
        assert!(into(&above.join("Computers").join("desk-b").join("C")));
        assert!(into(&elsewhere.join("Otherdesk folder").join("computers")));
        assert!(into(&PathBuf::from(computers.to_string_lossy().to_uppercase())));
        // Its short name, on disks that give them.
        let short = dir.path().join("OTHERD~1");
        if short.exists() {
            assert!(into(&short.join("COMPUT~1")) || !short.join("COMPUT~1").exists());
            assert!(into(&short.join("Computers")));
        }
        for fine in [dir.path(), &otherdesk, &above, &elsewhere, &otherdesk.join("nothing here")] {
            assert!(!into(fine), "{}", fine.display());
        }
        // A link that leads to itself ends too.
        let ring = junction("ring", &dir.path().join("ring"));
        assert!(into(&ring));
    }

    #[test]
    fn times_survive_the_trip() {
        let t = SystemTime::now();
        let back = system_time(filetime(t));
        let diff = back.duration_since(t).or_else(|_| t.duration_since(back)).unwrap();
        assert!(diff < Duration::from_micros(1));
    }
}
