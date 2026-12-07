//! A running Otherdesk: listens for connections, finds other computers, pairs
//! with them and keeps paired ones connected.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use otherdesk_proto::{DEFAULT_PORT, Message, PROTOCOL_VERSION, read_message, write_message};

use crate::discovery::{Discovery, Found, local_addresses};
use crate::identity::{DeviceId, Identity};
use crate::secure::{self, PairingCode, SecureReader, SecureWriter};
use crate::store::PairedStore;
use crate::{Error, Result};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const PING_EVERY: Duration = Duration::from_secs(3);
/// A connection with nothing received for this long is treated as gone.
const IDLE_TIMEOUT: Duration = Duration::from_secs(12);

pub struct NodeConfig {
    /// The name other computers show for this one.
    pub name: String,
    /// Folder for the device key and the paired list.
    pub home: PathBuf,
    /// Port to listen on. `None` tries the default port and falls back to any
    /// free one; discovery tells other computers which.
    pub port: Option<u16>,
    /// Advertise and look for computers on the local network.
    pub discovery: bool,
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            name: crate::identity::computer_name(),
            home: crate::identity::default_home(),
            port: None,
            discovery: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Something in [`Node::snapshot`] changed.
    Changed,
    /// Another computer wants to pair; both screens show the same code.
    PairingRequested { id: DeviceId, name: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub me: Me,
    /// Every computer we know of, paired or just seen, sorted by name.
    pub computers: Vec<Computer>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Me {
    pub name: String,
    pub id: DeviceId,
    pub port: u16,
    pub addresses: Vec<IpAddr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Computer {
    pub id: DeviceId,
    pub name: String,
    /// Where discovery last saw it; empty when it isn't on the network.
    pub addresses: Vec<SocketAddr>,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Status {
    /// On the network, not paired.
    Found,
    /// Dialing it.
    Connecting,
    /// Connected and waiting for both people to confirm the code.
    Pairing { code: PairingCode, confirmed_here: bool, confirmed_there: bool },
    /// Paired and connected.
    Connected,
    /// Paired, not connected right now.
    Paired,
}

impl Status {
    pub fn is_paired(self) -> bool {
        matches!(self, Status::Connected | Status::Paired)
    }
}

/// A handle to the running node. Clones share it.
#[derive(Clone)]
pub struct Node(Arc<Inner>);

struct Inner {
    me: Identity,
    port: u16,
    state: Mutex<State>,
    notify: Box<dyn Fn(Event) + Send + Sync>,
    next_serial: AtomicU64,
    discovery: Mutex<Option<Discovery>>,
    stopped: AtomicBool,
}

struct State {
    paired: PairedStore,
    found: HashMap<DeviceId, FoundComputer>,
    sessions: HashMap<DeviceId, Session>,
    dialing: HashSet<DeviceId>,
}

struct FoundComputer {
    name: String,
    addrs: Vec<SocketAddr>,
    fullname: String,
}

struct Session {
    serial: u64,
    name: String,
    /// Who dialed: decides which connection survives when both dial at once.
    initiator: DeviceId,
    writer: Arc<Mutex<SecureWriter>>,
    code: PairingCode,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Pairing { here: bool, there: bool },
    Connected,
}

impl Node {
    /// Loads (or creates) this computer's identity, starts listening and, if
    /// enabled, discovery. `notify` is called from background threads.
    pub fn start(config: NodeConfig, notify: impl Fn(Event) + Send + Sync + 'static) -> Result<Node> {
        let me = Identity::load_or_create(&config.home, config.name)?;
        let paired = PairedStore::load(&config.home)?;
        let listener = match config.port {
            Some(p) => TcpListener::bind(("0.0.0.0", p))?,
            None => TcpListener::bind(("0.0.0.0", DEFAULT_PORT)).or_else(|_| TcpListener::bind(("0.0.0.0", 0)))?,
        };
        let port = listener.local_addr()?.port();
        let inner = Arc::new(Inner {
            me,
            port,
            state: Mutex::new(State {
                paired,
                found: HashMap::new(),
                sessions: HashMap::new(),
                dialing: HashSet::new(),
            }),
            notify: Box::new(notify),
            next_serial: AtomicU64::new(1),
            discovery: Mutex::new(None),
            stopped: AtomicBool::new(false),
        });

        let weak = Arc::downgrade(&inner);
        spawn("otherdesk-listen", move || accept_loop(listener, weak));
        let weak = Arc::downgrade(&inner);
        spawn("otherdesk-upkeep", move || upkeep_loop(weak));

        if config.discovery {
            let weak = Arc::downgrade(&inner);
            let discovery = Discovery::start(&inner.me, port, move |found| {
                if let Some(inner) = weak.upgrade() {
                    on_found(&inner, found);
                }
            })?;
            *inner.discovery.lock().unwrap_or_else(|e| e.into_inner()) = Some(discovery);
        }
        Ok(Node(inner))
    }

    pub fn id(&self) -> DeviceId {
        self.0.me.id
    }

    pub fn port(&self) -> u16 {
        self.0.port
    }

    pub fn snapshot(&self) -> Snapshot {
        let inner = &self.0;
        let st = inner.state();
        let mut ids: HashSet<DeviceId> = st.found.keys().copied().collect();
        ids.extend(st.paired.iter().map(|(id, _)| id));
        ids.extend(st.sessions.keys().copied());
        ids.extend(st.dialing.iter().copied());
        let mut computers: Vec<Computer> = ids
            .into_iter()
            .map(|id| {
                let session = st.sessions.get(&id);
                let found = st.found.get(&id);
                let paired = st.paired.get(&id);
                let name = session
                    .map(|s| s.name.clone())
                    .or_else(|| paired.map(|p| p.name.clone()))
                    .or_else(|| found.map(|f| f.name.clone()))
                    .unwrap_or_else(|| id.short());
                let status = match session.map(|s| (s.phase, s.code)) {
                    Some((Phase::Pairing { here, there }, code)) => {
                        Status::Pairing { code, confirmed_here: here, confirmed_there: there }
                    }
                    Some((Phase::Connected, _)) => Status::Connected,
                    None if st.dialing.contains(&id) => Status::Connecting,
                    None if paired.is_some() => Status::Paired,
                    None => Status::Found,
                };
                Computer { id, name, addresses: found.map(|f| f.addrs.clone()).unwrap_or_default(), status }
            })
            .collect();
        computers.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        Snapshot {
            me: Me {
                name: inner.me.name.clone(),
                id: inner.me.id,
                port: inner.port,
                addresses: local_addresses(),
            },
            computers,
        }
    }

    /// Starts pairing with a computer discovery found.
    pub fn pair(&self, id: DeviceId) -> Result<()> {
        let addrs = {
            let st = self.0.state();
            if st.sessions.contains_key(&id) || st.dialing.contains(&id) {
                return Ok(());
            }
            st.found.get(&id).map(|f| f.addrs.clone()).ok_or(Error::NotFound)?
        };
        dial(&self.0, Some(id), addrs);
        Ok(())
    }

    /// Connects to an address directly, for when discovery can't see it.
    pub fn pair_address(&self, addr: SocketAddr) {
        dial(&self.0, None, vec![addr]);
    }

    /// This side's person confirmed that both screens show the same code.
    pub fn confirm(&self, id: DeviceId) {
        let send = {
            let mut st = self.0.state();
            let Some(session) = st.sessions.get_mut(&id) else { return };
            let Phase::Pairing { there, .. } = session.phase else { return };
            session.phase = Phase::Pairing { here: true, there };
            let writer = session.writer.clone();
            if there {
                complete_pairing(&mut st, id);
            }
            writer
        };
        send_on(&send, &Message::PairConfirm);
        self.0.changed();
    }

    /// Declines a pairing request, or cancels one we started.
    pub fn reject(&self, id: DeviceId) {
        let writer = self.0.state().sessions.get(&id).map(|s| s.writer.clone());
        if let Some(w) = writer {
            send_on(&w, &Message::PairReject);
            lock(&w).shutdown();
        }
        self.0.state().dialing.remove(&id);
        self.0.changed();
    }

    /// Forgets a paired computer, on both sides if it's connected.
    pub fn unpair(&self, id: DeviceId) -> Result<()> {
        let writer = {
            let mut st = self.0.state();
            st.paired.remove(&id)?;
            st.sessions.get(&id).map(|s| s.writer.clone())
        };
        if let Some(w) = writer {
            send_on(&w, &Message::Unpair);
            lock(&w).shutdown();
        }
        self.0.changed();
        Ok(())
    }

    /// Stops discovery and drops every connection.
    pub fn shutdown(&self) {
        self.0.stopped.store(true, Ordering::SeqCst);
        drop(self.0.discovery.lock().unwrap_or_else(|e| e.into_inner()).take());
        let writers: Vec<_> = self.0.state().sessions.values().map(|s| s.writer.clone()).collect();
        for w in writers {
            lock(&w).shutdown();
        }
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Never called with the state lock held: `notify` may read a snapshot.
    fn changed(&self) {
        (self.notify)(Event::Changed);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("spawning a thread");
}

/// Sends one message; a failed write closes the connection, and its reader
/// thread cleans up.
fn send_on(writer: &Mutex<SecureWriter>, msg: &Message) {
    let mut w = lock(writer);
    if write_message(&mut *w, msg).is_err() {
        w.shutdown();
    }
}

fn complete_pairing(st: &mut State, id: DeviceId) {
    let Some(session) = st.sessions.get_mut(&id) else { return };
    session.phase = Phase::Connected;
    let name = session.name.clone();
    if let Err(e) = st.paired.insert(id, name) {
        eprintln!("otherdesk: could not save the paired computer: {e}");
    }
}

fn accept_loop(listener: TcpListener, inner: Weak<Inner>) {
    for tcp in listener.incoming() {
        let Some(node) = inner.upgrade() else { return };
        if node.stopped.load(Ordering::SeqCst) {
            return;
        }
        let Ok(tcp) = tcp else { continue };
        spawn("otherdesk-peer", move || {
            let _ = run_connection(&node, tcp, false);
        });
    }
}

fn upkeep_loop(inner: Weak<Inner>) {
    loop {
        std::thread::sleep(PING_EVERY);
        let Some(node) = inner.upgrade() else { return };
        if node.stopped.load(Ordering::SeqCst) {
            return;
        }
        let (writers, to_dial) = {
            let st = node.state();
            let writers: Vec<_> = st.sessions.values().map(|s| s.writer.clone()).collect();
            let to_dial: Vec<_> = st
                .found
                .iter()
                .filter(|(id, _)| st.paired.contains(id) && !st.sessions.contains_key(id) && !st.dialing.contains(id))
                .map(|(id, f)| (*id, f.addrs.clone()))
                .collect();
            (writers, to_dial)
        };
        for w in writers {
            send_on(&w, &Message::Ping);
        }
        for (id, addrs) in to_dial {
            dial(&node, Some(id), addrs);
        }
    }
}

fn on_found(inner: &Arc<Inner>, found: Found) {
    let dial_now = {
        let mut st = inner.state();
        match found {
            Found::Up { id, name, addrs, fullname } => {
                let ready = st.paired.contains(&id) && !st.sessions.contains_key(&id) && !st.dialing.contains(&id);
                let dial_addrs = addrs.clone();
                st.found.insert(id, FoundComputer { name, addrs, fullname });
                ready.then_some((id, dial_addrs))
            }
            Found::Down { fullname } => {
                st.found.retain(|_, f| f.fullname != fullname);
                None
            }
        }
    };
    if let Some((id, addrs)) = dial_now {
        dial(inner, Some(id), addrs);
    }
    inner.changed();
}

/// Tries each address in turn on a background thread; the first that answers
/// becomes the connection.
fn dial(inner: &Arc<Inner>, id: Option<DeviceId>, addrs: Vec<SocketAddr>) {
    if let Some(id) = id {
        inner.state().dialing.insert(id);
        inner.changed();
    }
    let inner = inner.clone();
    spawn("otherdesk-dial", move || {
        for addr in addrs {
            let Ok(tcp) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else { continue };
            // An address that answers may still be the wrong machine (another
            // network's 192.168.0.x, or ourselves); then try the next.
            if run_connection(&inner, tcp, true).is_ok() {
                break;
            }
        }
        if let Some(id) = id
            && inner.state().dialing.remove(&id)
        {
            inner.changed();
        }
    });
}

/// Handshake, hello, then reads until the connection ends. Runs on the
/// connection's own thread. Errors only when the connection never got set up;
/// once it has, it returns `Ok` however it ends.
fn run_connection(inner: &Arc<Inner>, tcp: TcpStream, dialed: bool) -> Result<()> {
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut ch = if dialed { secure::connect(tcp, &inner.me)? } else { secure::accept(tcp, &inner.me)? };
    let remote = ch.remote;

    let trusted_here = inner.state().paired.contains(&remote);
    write_message(
        &mut ch.writer,
        &Message::Hello { version: PROTOCOL_VERSION, name: inner.me.name.clone(), trusted: trusted_here },
    )?;
    let (name, trusted_there) = match read_message(&mut ch.reader)? {
        Message::Hello { version, name, trusted } if version == PROTOCOL_VERSION => (name, trusted),
        Message::Hello { version, .. } => return Err(Error::Version(version)),
        _ => return Err(Error::Protocol),
    };
    ch.reader.tcp().set_read_timeout(Some(IDLE_TIMEOUT))?;

    let serial = inner.next_serial.fetch_add(1, Ordering::SeqCst);
    let initiator = if dialed { inner.me.id } else { remote };
    let writer = Arc::new(Mutex::new(ch.writer));
    let pairing = {
        let mut st = inner.state();
        st.dialing.remove(&remote);
        if let Some(existing) = st.sessions.get(&remote) {
            // Both sides dialed at once: both keep the one the lower ID dialed.
            let preferred = inner.me.id.min(remote);
            if existing.initiator == preferred && initiator != preferred {
                lock(&writer).shutdown();
                return Ok(());
            }
            lock(&existing.writer).shutdown();
        }
        let phase = if trusted_here && trusted_there {
            if let Err(e) = st.paired.insert(remote, name.clone()) {
                eprintln!("otherdesk: could not save the paired computer: {e}");
            }
            Phase::Connected
        } else {
            // One side forgot the other: start over on both.
            if trusted_here {
                let _ = st.paired.remove(&remote);
            }
            Phase::Pairing { here: false, there: false }
        };
        st.sessions.insert(
            remote,
            Session { serial, name: name.clone(), initiator, writer: writer.clone(), code: ch.code, phase },
        );
        matches!(phase, Phase::Pairing { .. })
    };
    inner.changed();
    if pairing && !dialed {
        (inner.notify)(Event::PairingRequested { id: remote, name });
    }

    // Ends on disconnect, timeout, a garbled message, or the other side
    // leaving; all of them just close the connection.
    let _ = read_loop(inner, remote, serial, &writer, &mut ch.reader);

    lock(&writer).shutdown();
    {
        let mut st = inner.state();
        if st.sessions.get(&remote).is_some_and(|s| s.serial == serial) {
            st.sessions.remove(&remote);
        }
    }
    inner.changed();
    Ok(())
}

fn read_loop(
    inner: &Arc<Inner>,
    remote: DeviceId,
    serial: u64,
    writer: &Mutex<SecureWriter>,
    reader: &mut SecureReader,
) -> Result<()> {
    loop {
        let msg = match read_message(reader) {
            Ok(m) => m,
            Err(e) if e.is_disconnect() => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        match msg {
            Message::Ping => send_on(writer, &Message::Pong),
            Message::Pong => {}
            Message::PairConfirm => {
                {
                    let mut st = inner.state();
                    let Some(session) = st.sessions.get_mut(&remote).filter(|s| s.serial == serial) else {
                        return Ok(());
                    };
                    if let Phase::Pairing { here, .. } = session.phase {
                        session.phase = Phase::Pairing { here, there: true };
                        if here {
                            complete_pairing(&mut st, remote);
                        }
                    }
                }
                inner.changed();
            }
            Message::PairReject => return Ok(()),
            Message::Unpair => {
                inner.state().paired.remove(&remote)?;
                return Ok(());
            }
            // Clipboard, input and focus come in later steps.
            Message::Hello { .. } | Message::Clipboard(_) | Message::Input(_) | Message::Focus(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn node(home: &std::path::Path, name: &str) -> Node {
        let config = NodeConfig { name: name.into(), home: home.to_owned(), port: Some(0), discovery: false };
        Node::start(config, |_| {}).unwrap()
    }

    fn addr(n: &Node) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], n.port()))
    }

    fn status_of(n: &Node, other: DeviceId) -> Option<Status> {
        n.snapshot().computers.into_iter().find(|c| c.id == other).map(|c| c.status)
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn code_of(n: &Node, other: DeviceId) -> Option<PairingCode> {
        match status_of(n, other)? {
            Status::Pairing { code, .. } => Some(code),
            _ => None,
        }
    }

    fn pair(a: &Node, b: &Node) {
        a.pair_address(addr(b));
        wait_for("both sides to start pairing", || code_of(a, b.id()).is_some() && code_of(b, a.id()).is_some());
        assert_eq!(code_of(a, b.id()), code_of(b, a.id()), "both screens show the same code");
        a.confirm(b.id());
        // One confirmation is not enough.
        std::thread::sleep(Duration::from_millis(200));
        assert!(matches!(status_of(b, a.id()), Some(Status::Pairing { confirmed_there: true, .. })));
        b.confirm(a.id());
        wait_for("both to connect", || {
            status_of(a, b.id()) == Some(Status::Connected) && status_of(b, a.id()) == Some(Status::Connected)
        });
    }

    #[test]
    fn pairing_needs_both_confirmations_and_survives_a_restart() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        pair(&a, &b);

        // Restart A: it reconnects to B without asking anyone again.
        a.shutdown();
        wait_for("B to notice", || status_of(&b, a.id()) == Some(Status::Paired));
        let a2 = node(ha.path(), "desk-a");
        assert_eq!(a2.id(), a.id());
        assert_eq!(status_of(&a2, b.id()), Some(Status::Paired));
        a2.pair_address(addr(&b));
        wait_for("reconnect", || {
            status_of(&a2, b.id()) == Some(Status::Connected) && status_of(&b, a2.id()) == Some(Status::Connected)
        });
    }

    #[test]
    fn rejecting_leaves_nothing_paired() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        a.pair_address(addr(&b));
        wait_for("pairing request", || code_of(&b, a.id()).is_some());
        b.reject(a.id());
        wait_for("both to drop it", || status_of(&a, b.id()).is_none() && status_of(&b, a.id()).is_none());
    }

    #[test]
    fn unpairing_forgets_on_both_sides() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        pair(&a, &b);
        a.unpair(b.id()).unwrap();
        wait_for("both to forget", || status_of(&a, b.id()).is_none() && status_of(&b, a.id()).is_none());
        // And B's copy on disk is gone too.
        let b2 = node(hb.path(), "desk-b");
        assert_eq!(status_of(&b2, a.id()), None);
    }
}
