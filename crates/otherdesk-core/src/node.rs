//! A running Otherdesk: listens for connections, finds other computers, pairs
//! with them and keeps paired ones connected.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use otherdesk_platform::{Clipboard, DesktopEditor, DesktopId, Desktops, DriveMounter, FileSource, Screens};
use otherdesk_proto::{
    DEFAULT_PORT, InternetAddr, MAX_FRAME_BYTES, MAX_STRANGER_FRAME_BYTES, Message, PROTOCOL_VERSION, SCREEN_PORT,
    UpdateReply, encode_frame, read_message, read_message_within, write_message,
};

use crate::bridge::system_proxies;
use crate::clipboard::{Copied, Polled, SharedClipboard};
use crate::discovery::{Discovery, Found, local_addresses};
use crate::drives::{DriveState, Mount};
use crate::files::Offered;
use crate::identity::{DeviceId, Identity};
use crate::internet::{Bind, Handlers, Internet, Path, Peer, Reach, Servers, Target};
use crate::outbox::Outbox;
use crate::pairing::{self, Pace, PairingCode};
use crate::problem::Problem;
use crate::quality::{Latency, Quality, RoundTrips, Streaming};
use crate::secure::{self, SecureReader, SecureWriter};
use crate::settings::{Settings, StreamSettings};
use crate::slots::{Slot, Slots};
use crate::store::PairedStore;
use crate::{Error, Result};

pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a connection may take, in all, from its first byte to saying
/// what it is for.
const SETUP_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 15 });
/// Connections to this computer still being set up, at most: in all, and
/// from one address. Paired computers leave these as soon as they prove who
/// they are, and open several at once (files, drives, a screen).
const MOST_ARRIVING: (usize, usize) = (64, 16);
/// Computers waiting here to be paired with, at most, counted the same way.
/// Few, as each has a code that one waiting elsewhere could match (see
/// [`crate::pairing`]).
const MOST_ASKING: (usize, usize) = (4, 2);
/// When all those places are taken: worth trying again so much later.
const ASK_AGAIN: Duration = Duration::from_secs(60);
/// How long after the person here asked to pair with a computer it may still
/// connect for that itself, without waiting for its turn.
const WANTED_FOR: Duration = Duration::from_secs(120);
/// Computers whose Otherdesk version is kept, at most, besides the paired
/// and connected ones.
const MOST_VERSIONS: usize = 256;
/// Letters kept of what an unknown computer says its name or version is.
const MOST_LETTERS: usize = 128;
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const PING_EVERY: Duration = Duration::from_secs(3);
/// A connection with nothing received for this long is treated as gone.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(12);
/// How long a file transfer may stall (Explorer asking whether to replace a
/// file, a slow disk) before it is given up.
const FILE_TIMEOUT: Duration = Duration::from_secs(300);
/// How often to look for a new copy: fast enough that it is there by the time
/// you reach the other keyboard.
const CLIPBOARD_POLL: Duration = Duration::from_millis(250);
/// How long a computer may take to answer over the internet: finding it
/// through the relay and punching through NATs takes a few round trips.
pub(crate) const INTERNET_TIMEOUT: Duration = Duration::from_secs(15);
/// Between two looks for a paired computer at their meeting point: it is
/// there only while it doesn't know how to reach this one.
const MEET_EVERY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });
/// Between two tries, at the same addresses, to reach a computer connected
/// over the internet on the local network instead: it may be back on it.
const LAN_EVERY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
/// How long a saved address may take to answer: less than one the computer
/// was just at, as most are from other networks and all of them are tried.
const SAVED_TIMEOUT: Duration = Duration::from_secs(1);
/// Between two tries at the saved addresses of a computer that isn't
/// connected.
const SAVED_EVERY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
/// How long a computer may take to wake up before it is said not to.
pub(crate) const WAKING_FOR: Duration = Duration::from_secs(150);
/// How long "didn't wake up" is said afterwards.
const NO_ANSWER_SHOWN: Duration = Duration::from_secs(600);
/// How long a computer asked to update may take to answer: it asks GitHub
/// for the newest release first.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a computer that said it is updating may take to come back on
/// the new version: it downloads it, and may wait for the person there to
/// let setup make changes.
const UPDATING_FOR: Duration = Duration::from_secs(600);
/// How long it is said that an update failed, at least, however often the
/// computer connects meanwhile.
const FAILURE_SHOWN: Duration = Duration::from_secs(30);
/// How long what went wrong with a computer is said afterwards, unless it
/// goes wrong again.
const PROBLEM_SHOWN: Duration = Duration::from_secs(600);
/// Between two tries to start discovery, when it can't: every so many
/// rounds of pings.
const DISCOVERY_ROUNDS: u32 = 10;

/// What updates this computer's Otherdesk when a paired computer asks
/// ([`Message::Update`]); it hears that computer's name. It answers soon
/// (asking GitHub what's newest is fine) and does the rest in the
/// background.
pub type Updater = Arc<dyn Fn(&str) -> UpdateReply + Send + Sync>;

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
    /// Reachable only from this computer (127.0.0.1), with no discovery: for
    /// running two copies side by side in tests. Windows doesn't ask to let
    /// it through the firewall.
    pub local_only: bool,
    /// The clipboard to share with paired computers; `None` shares nothing.
    pub clipboard: Option<Box<dyn Clipboard>>,
    /// Screen capture, video and viewer windows; `None` shares no screens.
    pub screens: Option<Arc<dyn Screens>>,
    /// This computer's virtual desktops, to show other computers on;
    /// `None` shows none.
    pub desktops: Option<Box<dyn Desktops>>,
    /// Shows paired computers' drives here (in This PC, on Windows);
    /// `None` shows none.
    pub mounter: Option<Arc<dyn DriveMounter>>,
    /// Updates this computer when a paired one asks; `None` refuses.
    pub updater: Option<Updater>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            name: crate::identity::computer_name(),
            home: crate::identity::default_home(),
            port: None,
            discovery: true,
            local_only: false,
            clipboard: match otherdesk_platform::system_clipboard() {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!("otherdesk: the clipboard won't be shared: {e}");
                    None
                }
            },
            screens: otherdesk_platform::system_screens().ok(),
            desktops: otherdesk_platform::system_desktops().ok(),
            mounter: otherdesk_platform::system_drive_mounter(),
            updater: None,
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
    /// Among those just seen are some that can't be paired with, because
    /// they run an incompatible Otherdesk ([`Computer::problem`] says so).
    pub computers: Vec<Computer>,
    /// The last copy shared with or from another computer.
    pub clipboard: Option<ClipboardActivity>,
    pub settings: Settings,
    /// This computer's virtual desktops, and which computer each shows.
    pub desktops: Vec<DesktopView>,
    /// Paired computers watching this one's screen now.
    pub watched_by: Vec<String>,
    /// Whether Otherdesk can make and remove desktops here
    /// ([`Node::make_desktop`]), or people have to do it themselves.
    pub can_make_desktops: bool,
    /// Paired computers looking at this one's drives now.
    pub browsed_by: Vec<String>,
    /// Whether paired computers' drives can be shown here at all.
    pub can_show_drives: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DesktopView {
    pub id: DesktopId,
    pub name: String,
    /// The one showing now.
    pub current: bool,
    /// The paired computer it shows, if any.
    pub computer: Option<DeviceId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClipboardActivity {
    pub what: Copied,
    /// The computer it was copied on; `None` for this one.
    pub from: Option<String>,
    /// The computers it went to, when copied here.
    pub to: Vec<String>,
    /// Why it wasn't sent (copied here) or pasted (copied there), if so.
    pub refused: Option<String>,
    pub at: Instant,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Me {
    pub name: String,
    pub id: DeviceId,
    pub port: u16,
    pub addresses: Vec<IpAddr>,
    /// Whether this computer's clipboard is shared with paired ones.
    pub clipboard: bool,
    /// Whether paired computers can reach this one over the internet.
    pub internet: InternetStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InternetStatus {
    /// Turned off: only the local network.
    Off,
    /// Turned on, not connected to the relay (yet).
    Connecting,
    /// Connected to the relay: paired computers can reach this one.
    Online,
    /// Couldn't start (a relay address that isn't one, say); why.
    Failed(String),
    /// Started, and its servers don't answer or turn it away; why. It keeps
    /// trying.
    Unreachable(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Computer {
    pub id: DeviceId,
    pub name: String,
    /// Where discovery last saw it; empty when it isn't on the network.
    pub addresses: Vec<SocketAddr>,
    pub status: Status,
    /// Its drives, shown here, when it lets this computer open them.
    pub drive: Option<DriveState>,
    /// Whether it can be woken up from here ([`Node::wake`]).
    pub wake: Wake,
    /// How it is connected, while it is: [`None`] when it isn't, or over
    /// the internet before the path is known.
    pub link: Option<Link>,
    /// Whether it has said how to reach it over the internet. A paired
    /// computer says each time it connects; one that hasn't yet (it last
    /// connected on an older Otherdesk, with its internet off) is looked
    /// for at their meeting point, where an Otherdesk that has them waits.
    pub internet: bool,
    /// Which Otherdesk it runs, as it last said; [`None`] before it has.
    pub version: Option<PeerVersion>,
    /// Asking it to update ([`Node::update_remote`]), and how that went.
    pub update: RemoteUpdate,
    /// How long a message takes to it and back, while connected, once
    /// measured (a few seconds after it connects).
    pub latency: Option<Latency>,
    /// While its screen shows here: what the stream carries, and the delay
    /// it adds.
    pub streaming: Option<Streaming>,
    /// Why it isn't connected, or couldn't be paired with, the last time
    /// it was tried; [`None`] while it is being tried or connected (but
    /// see [`Problem::NotSaved`]), before it was, and a while afterwards.
    pub problem: Option<Problem>,
}

impl Computer {
    /// How good the connection to it is, while connected and measured:
    /// from the screen's stream while it shows here (that delay is the one
    /// felt), otherwise from the connection itself.
    pub fn quality(&self) -> Option<Quality> {
        self.streaming.and_then(|s| s.latency).or(self.latency).map(|l| l.quality())
    }
}

/// Which Otherdesk another computer runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerVersion {
    /// The protocol it speaks: it talks with this computer only when that
    /// is this one's ([`PROTOCOL_VERSION`]).
    pub protocol: u16,
    /// Its version, like "0.2.0", when it said: computers older than this
    /// feature, or seen only on the network, don't.
    pub app: Option<String>,
}

impl PeerVersion {
    /// Whether it can talk with this computer.
    pub fn compatible(&self) -> bool {
        self.protocol == PROTOCOL_VERSION
    }
}

/// Asking another computer to update itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RemoteUpdate {
    #[default]
    Idle,
    /// Waiting for its answer.
    Asking,
    /// What it answered. [`UpdateReply::Started`] lasts until it comes
    /// back on the version it went to; when it comes back on the one it
    /// had, or on none within ten minutes, it becomes
    /// [`UpdateReply::Refused`], saying so. That, like
    /// [`RemoteUpdate::Failed`], goes away the next time it connects.
    Answered(UpdateReply),
    /// It couldn't be asked, and why.
    Failed(String),
}

/// Whether a computer can be woken up from here, and how that went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// It never told this computer its network adapters' addresses.
    Unknown,
    /// This computer isn't on the network it was last on: the packets
    /// that wake it can't reach it from here (not over the internet either).
    Away,
    /// It can be woken up from here.
    Ready,
    /// Packets were sent a moment ago; waiting for it to connect.
    Waking,
    /// Packets were sent, and it didn't connect within [`WAKING_FOR`].
    NoAnswer,
}

/// How a connected computer is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// On the local network.
    Local,
    /// Over the internet, straight to its IPv6 address.
    Ipv6,
    /// Over the internet, straight to its IPv4 address: through the NATs on
    /// the way, by hole punching.
    Ipv4,
    /// Over the internet, through the relay: the NATs on the way (carrier-
    /// grade NAT on both sides, say) let nothing straight through.
    Relay,
}

impl Link {
    /// Over the internet rather than the local network.
    pub fn over_internet(self) -> bool {
        self != Link::Local
    }

    /// The link a path is, with `ours` this computer's addresses.
    fn of(path: Path, ours: &[IpAddr]) -> Link {
        match path {
            Path::Relay => Link::Relay,
            Path::Direct(ip) => match ip.to_canonical() {
                ip if is_local(ip) || same_ipv6_network(ip, ours) => Link::Local,
                IpAddr::V4(_) => Link::Ipv4,
                IpAddr::V6(_) => Link::Ipv6,
            },
        }
    }
}

/// Whether `ip` is on a local network, not the internet.
fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unicast_link_local() || ip.is_unique_local(),
    }
}

/// Whether `ip` is a public IPv6 address on one of this computer's networks
/// (`ours`): the router hands every computer on a network an address under
/// the same /64, so the two are side by side, whatever the address says.
fn same_ipv6_network(ip: IpAddr, ours: &[IpAddr]) -> bool {
    let IpAddr::V6(ip) = ip else { return false };
    ours.iter().any(|o| matches!(o, IpAddr::V6(o) if o.segments()[..4] == ip.segments()[..4]))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Status {
    /// On the network, not paired.
    Found,
    /// Dialing it to pair. (A paired computer being dialed again stays
    /// [`Status::Paired`].)
    Connecting,
    /// Connected and waiting for both people to confirm the code.
    Pairing { code: PairingCode, confirmed_here: bool, confirmed_there: bool },
    /// Paired and connected.
    Connected,
    /// Paired, not connected right now; it is dialed again every few
    /// seconds until it answers.
    Paired,
}

impl Status {
    pub fn is_paired(self) -> bool {
        matches!(self, Status::Connected | Status::Paired)
    }
}

/// A handle to the running node. Clones share it.
#[derive(Clone)]
pub struct Node(pub(crate) Arc<Inner>);

pub(crate) struct Inner {
    pub(crate) me: Identity,
    home: PathBuf,
    settings: Mutex<Settings>,
    port: u16,
    state: Mutex<State>,
    notify: Box<dyn Fn(Event) + Send + Sync>,
    pub(crate) next_serial: AtomicU64,
    discovery: Mutex<Option<Discovery>>,
    /// Whether to advertise and look for computers on the local network.
    discovers: bool,
    /// Room for connections being set up, and for computers waiting to be
    /// paired with.
    arriving: Slots,
    asking: Slots,
    clipboard: Option<SharedClipboard>,
    pub(crate) screens: Option<Arc<dyn Screens>>,
    desktop_editor: Option<Arc<dyn DesktopEditor>>,
    pub(crate) mounter: Option<Arc<dyn DriveMounter>>,
    updater: Option<Updater>,
    pub(crate) stopped: AtomicBool,
    /// This is the screen host ([`Node::start_screen_host`]).
    pub(crate) screen_host: bool,
    /// Where the internet endpoint binds.
    internet_bind: Mutex<Bind>,
    /// Which proxies the internet goes through.
    internet_proxies: Mutex<crate::bridge::Lookup>,
    /// Reaching paired computers over the internet, while turned on.
    internet: Mutex<Option<Arc<Internet>>>,
    /// Why the internet couldn't be turned on, if it couldn't.
    internet_error: Mutex<Option<String>>,
}

pub(crate) struct State {
    pub(crate) paired: PairedStore,
    found: HashMap<DeviceId, FoundComputer>,
    pub(crate) sessions: HashMap<DeviceId, Session>,
    /// Computers being dialed.
    dialing: HashMap<DeviceId, Dial>,
    /// How often computers that aren't paired may ask to pair.
    pace: Pace,
    /// Computers the person here asked to pair with, and when: each until
    /// one exchange with it begins, whichever side connected.
    wanted: HashMap<DeviceId, Instant>,
    /// What went wrong with each computer the last time it was tried, and
    /// when.
    problems: HashMap<DeviceId, (Problem, Instant)>,
    /// Where each paired computer listened when last connected, to dial it
    /// again even when discovery doesn't see it (yet).
    last_addr: HashMap<DeviceId, SocketAddr>,
    /// When each computer being woken was first sent packets, until it
    /// connects.
    waking: HashMap<DeviceId, Instant>,
    last_clip: Option<ClipboardActivity>,
    /// Computers watching this one's screen: (connection serial, name).
    pub(crate) watchers: Vec<(u64, String)>,
    pub(crate) audio_links: HashMap<(DeviceId, u64), std::sync::mpsc::SyncSender<SecureWriter>>,
    /// This computer's virtual desktops, as last seen.
    pub(crate) desktops: Vec<DesktopView>,
    /// Paired computers' drives shown here.
    pub(crate) mounts: HashMap<DeviceId, Mount>,
    /// Computers looking at this one's drives: (connection serial, name).
    pub(crate) browsers: Vec<(u64, String)>,
    /// Which Otherdesk each computer met runs, as it last said.
    versions: HashMap<DeviceId, PeerVersion>,
    /// Paired computers asked to update, how that went, and since when.
    updates: HashMap<DeviceId, (RemoteUpdate, Instant)>,
    /// When each paired computer was last looked for at their meeting point.
    met: HashMap<DeviceId, Instant>,
    /// When each computer connected over the internet was last tried on the
    /// local network, and where.
    tried_lan: HashMap<DeviceId, (Instant, Vec<SocketAddr>)>,
    /// When the saved addresses of each computer not connected were last
    /// tried.
    tried_saved: HashMap<DeviceId, Instant>,
    /// Paired computers whose screens show here: what each stream carries.
    pub(crate) streams: HashMap<DeviceId, Streaming>,
}

struct FoundComputer {
    name: String,
    addrs: Vec<SocketAddr>,
    fullname: String,
    /// The protocol it announced, if it did.
    protocol: Option<u16>,
}

/// Where to dial a computer on the local network.
#[derive(Debug, Default, PartialEq)]
struct Places {
    /// Where discovery sees it, or it listened since this Otherdesk started.
    near: Vec<SocketAddr>,
    /// Where else it listened before, as kept on disk. It may be long gone
    /// from there, with another computer in its place.
    saved: Vec<SocketAddr>,
}

impl From<Vec<SocketAddr>> for Places {
    fn from(near: Vec<SocketAddr>) -> Self {
        Places { near, saved: Vec::new() }
    }
}

/// A computer being dialed.
#[derive(Clone)]
struct Dial {
    /// Only the dial with this number takes the mark away.
    number: u64,
    /// The person cancelled it, or unpaired the computer: whatever answers
    /// is hung up on.
    cancelled: Arc<AtomicBool>,
    /// The computer began agreeing on a code. However that ends, no other
    /// address is tried: asking to pair once is one attempt.
    begun: Arc<AtomicBool>,
}

impl Dial {
    fn begun(&self) -> bool {
        self.begun.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

pub(crate) struct Session {
    pub(crate) serial: u64,
    pub(crate) name: String,
    /// Who dialed: decides which connection survives when both dial at once.
    initiator: DeviceId,
    outbox: Arc<Outbox>,
    pub(crate) phase: Phase,
    /// How it is reached: where it listens, for fetching the files it
    /// offers, opening its drives and showing its screen.
    pub(crate) route: Route,
    /// Times its `Ping`s there and back.
    pub(crate) round_trips: RoundTrips,
}

/// How a connected computer is reached.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Route {
    /// On the local network, where it listens.
    Lan(SocketAddr),
    /// Over the internet ([`crate::internet`]).
    Internet,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Phase {
    /// Both have the code ([`pairing::agree`]); who confirmed it.
    Pairing {
        code: PairingCode,
        here: bool,
        there: bool,
    },
    Connected,
}

impl Node {
    /// Loads (or creates) this computer's identity, starts listening and, if
    /// enabled, discovery. `notify` is called from background threads.
    pub fn start(config: NodeConfig, notify: impl Fn(Event) + Send + Sync + 'static) -> Result<Node> {
        Self::begin(config, Box::new(notify), false)
    }

    /// Starts the screen host: the copy of Otherdesk a Windows service
    /// keeps running as SYSTEM on the computer's own screen, so paired
    /// computers see and use it locked, on the sign-in screen or on a UAC
    /// prompt too. It shares `home` (identity, paired computers, settings)
    /// with the person's Otherdesk, reading it again at each connection;
    /// listens on [`SCREEN_PORT`] unless `config.port` says otherwise;
    /// answers only `Watch`; and finds, dials and shares nothing else.
    pub fn start_screen_host(config: NodeConfig) -> Result<Node> {
        let config = NodeConfig {
            port: Some(config.port.unwrap_or(SCREEN_PORT)),
            discovery: false,
            clipboard: None,
            desktops: None,
            mounter: None,
            ..config
        };
        Self::begin(config, Box::new(|_| {}), true)
    }

    fn begin(config: NodeConfig, notify: Box<dyn Fn(Event) + Send + Sync>, screen_host: bool) -> Result<Node> {
        let me = Identity::load_or_create(&config.home, config.name)?;
        let paired = PairedStore::load(&config.home)?;
        let settings = Settings::load(&config.home)?;
        let ip = if config.local_only { "127.0.0.1" } else { "0.0.0.0" };
        let listener = match config.port {
            Some(p) => TcpListener::bind((ip, p))?,
            None => TcpListener::bind((ip, DEFAULT_PORT)).or_else(|_| TcpListener::bind((ip, 0)))?,
        };
        let port = listener.local_addr()?.port();
        let inner = Arc::new(Inner {
            me,
            home: config.home,
            settings: Mutex::new(settings),
            port,
            state: Mutex::new(State {
                paired,
                found: HashMap::new(),
                sessions: HashMap::new(),
                dialing: HashMap::new(),
                pace: Pace::default(),
                wanted: HashMap::new(),
                problems: HashMap::new(),
                last_addr: HashMap::new(),
                waking: HashMap::new(),
                last_clip: None,
                watchers: Vec::new(),
                audio_links: HashMap::new(),
                desktops: Vec::new(),
                mounts: HashMap::new(),
                browsers: Vec::new(),
                versions: HashMap::new(),
                updates: HashMap::new(),
                met: HashMap::new(),
                tried_lan: HashMap::new(),
                tried_saved: HashMap::new(),
                streams: HashMap::new(),
            }),
            notify,
            next_serial: AtomicU64::new(1),
            discovery: Mutex::new(None),
            discovers: config.discovery && !config.local_only && !screen_host,
            arriving: Slots::new(MOST_ARRIVING.0, MOST_ARRIVING.1),
            asking: Slots::new(MOST_ASKING.0, MOST_ASKING.1),
            clipboard: config.clipboard.map(SharedClipboard::new),
            desktop_editor: config.desktops.as_ref().and_then(|d| d.editor()),
            screens: config.screens,
            mounter: config.mounter,
            updater: config.updater,
            stopped: AtomicBool::new(false),
            screen_host,
            internet_bind: Mutex::new(if config.local_only { Bind::Loopback } else { Bind::Everywhere }),
            // Tests go by their own, not this computer's.
            internet_proxies: Mutex::new(if cfg!(test) { Arc::new(|_| Vec::new()) } else { system_proxies() }),
            internet: Mutex::new(None),
            internet_error: Mutex::new(None),
        });

        let weak = Arc::downgrade(&inner);
        spawn("otherdesk-listen", move || accept_loop(listener, weak));
        if screen_host {
            return Ok(Node(inner));
        }
        start_internet(&inner);
        let weak = Arc::downgrade(&inner);
        spawn("otherdesk-upkeep", move || upkeep_loop(weak));
        if inner.clipboard.is_some() {
            let weak = Arc::downgrade(&inner);
            spawn("otherdesk-clipboard", move || clipboard_loop(weak));
        }
        if let (Some(_), Some(desktops)) = (&inner.screens, config.desktops) {
            let weak = Arc::downgrade(&inner);
            spawn("otherdesk-desktops", move || crate::screen::desktops_loop(weak, desktops));
        }

        // Without it, paired computers still connect: they are dialed where
        // they last were.
        if let Err(e) = start_discovery(&inner) {
            eprintln!("otherdesk: can't look for computers on this network yet: {e}");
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
        let internet = inner.internet();
        let ours = std::cell::OnceCell::new();
        let networks = std::cell::OnceCell::new();
        let here = |addrs: &[SocketAddr]| crate::wake::among(addrs, networks.get_or_init(crate::wake::networks));
        let st = inner.state();
        let mut ids: HashSet<DeviceId> = st.found.keys().copied().collect();
        ids.extend(st.paired.iter().map(|(id, _)| id));
        ids.extend(st.sessions.keys().copied());
        ids.extend(st.dialing.keys().copied());
        let mut computers: Vec<Computer> =
            ids.into_iter()
                .map(|id| {
                    let session = st.sessions.get(&id);
                    let found = st.found.get(&id);
                    let paired = st.paired.get(&id);
                    let name = session
                        .map(|s| s.name.clone())
                        .or_else(|| paired.map(|p| p.name.clone()))
                        .or_else(|| found.map(|f| f.name.clone()))
                        .unwrap_or_else(|| id.short());
                    let status = match session.map(|s| s.phase) {
                        Some(Phase::Pairing { code, here, there }) => {
                            Status::Pairing { code, confirmed_here: here, confirmed_there: there }
                        }
                        Some(Phase::Connected) => Status::Connected,
                        // Dialed again in the background: it stays where it is.
                        None if paired.is_some() => Status::Paired,
                        None if st.dialing.contains_key(&id) => Status::Connecting,
                        None => Status::Found,
                    };
                    let version =
                        st.versions.get(&id).cloned().or_else(|| {
                            found.and_then(|f| f.protocol).map(|protocol| PeerVersion { protocol, app: None })
                        });
                    let last = st.problems.get(&id).filter(|(_, at)| at.elapsed() < PROBLEM_SHOWN).map(|(p, _)| p);
                    let problem = match status {
                        Status::Connecting | Status::Pairing { .. } => None,
                        Status::Connected => last.filter(|p| matches!(p, Problem::NotSaved(_))).cloned(),
                        Status::Found | Status::Paired => match &version {
                            Some(v) if !v.compatible() => Some(Problem::Incompatible { protocol: v.protocol }),
                            _ => last.cloned(),
                        },
                    };
                    Computer {
                        id,
                        name,
                        addresses: found.map(|f| f.addrs.clone()).unwrap_or_default(),
                        status,
                        drive: st.mounts.get(&id).map(|m| m.state.clone()),
                        wake: match (paired, st.waking.get(&id).map(Instant::elapsed)) {
                            (None, _) => Wake::Unknown,
                            (Some(_), Some(t)) if t < WAKING_FOR => Wake::Waking,
                            (Some(_), Some(t)) if t < WAKING_FOR + NO_ANSWER_SHOWN => Wake::NoAnswer,
                            (Some(p), _) if p.macs.is_empty() => Wake::Unknown,
                            (Some(p), _) if !here(&p.addrs) => Wake::Away,
                            (Some(_), _) => Wake::Ready,
                        },
                        link: session.filter(|s| s.phase == Phase::Connected).and_then(|s| match s.route {
                            Route::Lan(_) => Some(Link::Local),
                            Route::Internet => {
                                let peer = paired.and_then(|p| p.internet.as_ref()).and_then(peer_of)?;
                                let path = internet.as_ref()?.path(&peer.key)?;
                                Some(Link::of(path, ours.get_or_init(local_addresses)))
                            }
                        }),
                        internet: paired.is_some_and(|p| p.internet.is_some()),
                        version,
                        update: st.updates.get(&id).map(|(u, _)| u.clone()).unwrap_or_default(),
                        latency: session
                            .filter(|s| s.phase == Phase::Connected)
                            .and_then(|s| s.round_trips.latency(Instant::now())),
                        streaming: st.streams.get(&id).copied(),
                        problem,
                    }
                })
                .collect();
        computers.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        Snapshot {
            me: Me {
                name: inner.me.name.clone(),
                id: inner.me.id,
                port: inner.port,
                addresses: local_addresses(),
                clipboard: inner.clipboard.is_some(),
                internet: inner.internet_status(),
            },
            computers,
            clipboard: st.last_clip.clone(),
            settings: inner.settings(),
            desktops: st.desktops.clone(),
            watched_by: st.watchers.iter().map(|(_, name)| name.clone()).collect(),
            can_make_desktops: inner.desktop_editor.is_some() && inner.screens.is_some(),
            browsed_by: st.browsers.iter().map(|(_, name)| name.clone()).collect(),
            can_show_drives: inner.mounter.is_some(),
        }
    }

    /// Opens a paired computer's drives in the file manager (Explorer), or
    /// tries again to show them here if that failed.
    pub fn show_drive(&self, computer: DeviceId) -> Result<()> {
        let mounter = self.0.mounter.clone().ok_or(otherdesk_platform::PlatformError::Unsupported)?;
        let (state, serial) = {
            let st = self.0.state();
            let m = st.mounts.get(&computer).ok_or(Error::NotFound)?;
            (m.state.clone(), m.serial)
        };
        match state {
            DriveState::Ready(path) => mounter.show(&path)?,
            DriveState::Failed(_) => crate::drives::offered(&self.0, computer, serial, true),
            DriveState::Opening => {}
        }
        Ok(())
    }

    /// Makes virtual desktop `desktop` show `computer`'s screen, or nothing
    /// special with `None`.
    pub fn set_desktop(&self, desktop: &DesktopId, computer: Option<DeviceId>) -> Result<()> {
        let mut settings = self.settings();
        match computer {
            Some(c) => {
                // One desktop per computer: tying it to another unties it here.
                let hex = c.to_hex();
                settings.desktops.retain(|_, v| *v != hex);
                settings.desktops.insert(desktop.0.clone(), hex);
            }
            None => {
                settings.desktops.remove(&desktop.0);
            }
        }
        self.set_settings(settings)
    }

    /// Makes a virtual desktop named after paired computer `computer` that
    /// shows its screen.
    pub fn make_desktop(&self, computer: DeviceId) -> Result<DesktopId> {
        let editor = self.0.desktop_editor.clone().ok_or(otherdesk_platform::PlatformError::Unsupported)?;
        let name = self.0.state().paired.get(&computer).map(|p| p.name.clone()).ok_or(Error::NotFound)?;
        let desktop = editor.create(&name)?;
        self.set_desktop(&desktop, Some(computer))?;
        Ok(desktop)
    }

    /// Removes virtual desktop `desktop`; its windows move next door.
    pub fn remove_desktop(&self, desktop: &DesktopId) -> Result<()> {
        let editor = self.0.desktop_editor.clone().ok_or(otherdesk_platform::PlatformError::Unsupported)?;
        editor.remove(desktop)?;
        self.set_desktop(desktop, None)
    }

    pub fn settings(&self) -> Settings {
        self.0.settings()
    }

    /// Changes this computer's settings and saves them.
    pub fn set_settings(&self, settings: Settings) -> Result<()> {
        settings.save(&self.0.home)?;
        let drives = settings.share_drives;
        let internet = settings.internet.clone();
        let before = std::mem::replace(&mut *self.0.settings.lock().unwrap_or_else(|e| e.into_inner()), settings);
        if before.internet != internet && !self.0.screen_host {
            start_internet(&self.0);
            // Tell paired computers how to reach this one now.
            let msg = Message::Internet(Some(self.0.internet_addr()));
            for outbox in self.0.connected() {
                outbox.send(msg.clone());
            }
        }
        if before.share_drives != drives {
            // Tell paired computers, so they show or remove this one's drives.
            for outbox in self.0.connected() {
                outbox.send(Message::Drives(drives));
            }
        }
        self.0.changed();
        Ok(())
    }

    /// Starts pairing with a computer discovery found. How that goes shows
    /// in its [`Computer::status`], and what goes wrong in its
    /// [`Computer::problem`].
    pub fn pair(&self, id: DeviceId) -> Result<()> {
        let addrs = {
            let mut st = self.0.state();
            if st.sessions.contains_key(&id) || st.dialing.contains_key(&id) {
                return Ok(());
            }
            let addrs = st.found.get(&id).map(|f| f.addrs.clone()).ok_or(Error::NotFound)?;
            let now = Instant::now();
            st.wanted.retain(|_, asked| now.saturating_duration_since(*asked) < WANTED_FOR);
            st.wanted.insert(id, now);
            addrs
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
        let (outbox, paired) = {
            let mut st = self.0.state();
            let Some(session) = st.sessions.get_mut(&id) else {
                return;
            };
            let Phase::Pairing { code, there, .. } = session.phase else {
                return;
            };
            session.phase = Phase::Pairing { code, here: true, there };
            let outbox = session.outbox.clone();
            // With the lock held: the other computer's confirmation may
            // arrive now, and what paired computers say comes after this.
            outbox.send(Message::PairConfirm);
            if there {
                complete_pairing(&mut st, id);
            }
            (outbox, there)
        };
        if paired {
            greet(&self.0, &outbox);
        }
        self.0.changed();
    }

    /// Declines a pairing request, or cancels one we started, even while
    /// it is still being dialed.
    pub fn reject(&self, id: DeviceId) {
        {
            let mut st = self.0.state();
            st.cancel_dial(&id);
            // With the lock held: without a session, whoever reads the
            // connection gives up on it.
            if let Some(s) = st.sessions.remove(&id) {
                s.outbox.finish(Message::PairReject);
            }
        }
        self.0.changed();
    }

    /// Forgets a paired computer, on both sides if it's connected. It is
    /// forgotten, and disconnected, even when this returns an error: that
    /// couldn't be saved (which is tried again meanwhile), and the computer
    /// may be paired again after a restart.
    pub fn unpair(&self, id: DeviceId) -> Result<()> {
        let (names, saved) = {
            let mut st = self.0.state();
            let names = names_of(&st, id);
            st.cancel_dial(&id);
            let saved = st.forget(&id);
            if let Some(s) = st.sessions.remove(&id) {
                s.outbox.finish(Message::Unpair);
            }
            (names, saved)
        };
        self.0.untie_desktops(id);
        // Removing its drives waits for what is being read from them.
        let inner = self.0.clone();
        spawn("otherdesk-unpaired", move || crate::drives::unpaired(&inner, id, names));
        self.0.changed();
        saved
    }

    /// Stops discovery and drops every connection.
    /// Sends Wake-on-LAN packets to a paired computer that told this one
    /// its hardware addresses: wakes it if it sleeps (or is off) on this
    /// network and its network adapter is set to wake on them.
    pub fn wake(&self, id: DeviceId) -> Result<()> {
        self.0.wake(id)
    }

    /// Asks paired computer `id` to update itself to the newest Otherdesk
    /// release, even when it runs a version this one can't otherwise talk
    /// to. Its Otherdesk service is asked first, which updates it with
    /// nobody there; else its Otherdesk, where Windows asks the person
    /// there to let setup make changes. Waits for its answer (seconds: it
    /// asks GitHub first); [`Computer::update`] follows along meanwhile.
    pub fn update_remote(&self, id: DeviceId) -> Result<UpdateReply> {
        if !self.0.state().paired.contains(&id) {
            return Err(Error::NotFound);
        }
        self.0.state().updates.insert(id, (RemoteUpdate::Asking, Instant::now()));
        self.0.changed();
        let answer = ask_update(&self.0, id);
        let shown = match &answer {
            Ok(reply) => RemoteUpdate::Answered(reply.clone()),
            Err(e) => RemoteUpdate::Failed(e.to_string()),
        };
        {
            let mut st = self.0.state();
            // Not of one unpaired meanwhile.
            if st.paired.contains(&id) {
                st.updates.insert(id, (shown, Instant::now()));
            }
        }
        self.0.changed();
        answer
    }

    pub fn shutdown(&self) {
        self.0.stopped.store(true, Ordering::SeqCst);
        drop(self.0.discovery.lock().unwrap_or_else(|e| e.into_inner()).take());
        for session in self.0.state().sessions.values() {
            session.outbox.close();
        }
        crate::drives::forget_all(&self.0);
        let internet = lock(&self.0.internet).take();
        if let Some(internet) = internet {
            internet.close();
        }
    }
}

impl Inner {
    pub(crate) fn settings(&self) -> Settings {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Plays other computers' sound here, or not, from the window showing
    /// one: kept like any setting.
    pub(crate) fn set_stream_sound(&self, on: bool) {
        self.change_stream(|stream| stream.sound = on);
    }

    /// Keeps how the connection is doing over other computers' screens, or
    /// not, from the window showing one: kept like any setting.
    pub(crate) fn set_stream_overlay(&self, on: bool) {
        self.change_stream(|stream| stream.overlay = on);
    }

    /// Changes how screens are streamed here, saved if that changed it.
    fn change_stream(&self, change: impl FnOnce(&mut StreamSettings)) {
        let settings = {
            let mut settings = lock(&self.settings);
            let before = settings.stream;
            change(&mut settings.stream);
            if settings.stream == before {
                return;
            }
            settings.clone()
        };
        if let Err(e) = settings.save(&self.home) {
            eprintln!("otherdesk: can't save the settings: {e}");
        }
        self.changed();
    }

    /// Saves the paired computers if that failed before, drops what is no
    /// longer said to be wrong with any, and gives up on updates that take
    /// too long.
    fn tidy(&self) {
        let news = {
            let mut st = self.state();
            let saved = st.paired.save_again();
            let before = st.problems.len();
            st.problems.retain(|_, (problem, at)| match problem {
                Problem::NotSaved(_) => !saved,
                _ => at.elapsed() < PROBLEM_SHOWN,
            });
            st.expire_updates(Instant::now()) || st.problems.len() != before
        };
        if news {
            self.changed();
        }
    }

    /// Leaves no virtual desktop showing computer `id`.
    fn untie_desktops(&self, id: DeviceId) {
        let hex = id.to_hex();
        let settings = {
            let mut settings = lock(&self.settings);
            let before = settings.desktops.len();
            settings.desktops.retain(|_, computer| *computer != hex);
            if settings.desktops.len() == before {
                return;
            }
            settings.clone()
        };
        if let Err(e) = settings.save(&self.home) {
            eprintln!("otherdesk: can't save the settings: {e}");
        }
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn wake(self: &Arc<Self>, id: DeviceId) -> Result<()> {
        let (macs, addrs) = {
            let st = self.state();
            let paired = st.paired.get(&id).ok_or(Error::NotFound)?;
            (paired.macs.clone(), paired.addrs.clone())
        };
        if macs.is_empty() {
            return Err(Error::CantWake);
        }
        crate::wake::send(&macs, &addrs)?;
        let started = {
            let mut st = self.state();
            let connected = st.sessions.get(&id).is_some_and(|s| s.phase == Phase::Connected);
            let since = st.waking.get(&id).copied();
            match since {
                _ if connected => false,
                Some(since) if since.elapsed() < WAKING_FOR => false,
                _ => {
                    st.waking.insert(id, Instant::now());
                    true
                }
            }
        };
        if started {
            self.changed();
            // Then says it didn't wake up, if it didn't.
            let inner = Arc::downgrade(self);
            std::thread::Builder::new()
                .name("otherdesk-waking".into())
                .spawn(move || {
                    std::thread::sleep(WAKING_FOR);
                    if let Some(inner) = inner.upgrade() {
                        inner.changed();
                    }
                })
                .ok();
        }
        Ok(())
    }

    /// The screen host reads the paired computers and settings the
    /// person's Otherdesk keeps afresh at each connection.
    pub(crate) fn reload(&self) {
        use crate::screen::Told;
        // A live stream asks four times a second.
        static TOLD: Mutex<[Told; 2]> = Mutex::new([Told::new(), Told::new()]);
        let paired = PairedStore::load(&self.home).map(|paired| self.state().paired = paired);
        let settings = Settings::load(&self.home).map(|settings| *lock(&self.settings) = settings);
        let [of_paired, of_settings] = &mut *lock(&TOLD);
        of_paired.say("read the paired computers", paired.err());
        of_settings.say("read the settings", settings.err());
    }

    pub(crate) fn internet(&self) -> Option<Arc<Internet>> {
        lock(&self.internet).clone()
    }

    fn internet_status(&self) -> InternetStatus {
        if let Some(why) = lock(&self.internet_error).clone() {
            return InternetStatus::Failed(why);
        }
        match self.internet().map(|i| i.reach()) {
            None => InternetStatus::Off,
            Some(Reach::Online) => InternetStatus::Online,
            Some(Reach::Connecting) => InternetStatus::Connecting,
            Some(Reach::Failing(why)) => InternetStatus::Unreachable(why),
        }
    }

    /// What paired computers are told to reach this one over the internet:
    /// its key, which never changes, and its relay, while it has one. Said
    /// with the internet off too, so that turning it on later, with the
    /// computers already apart, is enough.
    fn internet_addr(&self) -> InternetAddr {
        let servers = Servers::parse(self.settings().internet.as_deref()).ok().flatten();
        addr_of(&Peer::here(&self.me, servers.as_ref()))
    }

    /// Where to say something to each paired computer connected.
    fn connected(&self) -> Vec<Arc<Outbox>> {
        self.state().sessions.values().filter(|s| s.phase == Phase::Connected).map(|s| s.outbox.clone()).collect()
    }

    /// Opens a connection to `peer`'s Otherdesk (or its screen host) the way
    /// `route` says. Over the internet it may take longer than `timeout`.
    pub(crate) fn open(
        &self,
        peer: DeviceId,
        route: Route,
        target: Target,
        timeout: Duration,
    ) -> io::Result<TcpStream> {
        let tcp = match route {
            Route::Lan(addr) => {
                let addr = match target {
                    Target::Main => addr,
                    Target::Screen => SocketAddr::new(addr.ip(), crate::screen::screen_port(peer)),
                };
                TcpStream::connect_timeout(&addr, timeout)?
            }
            Route::Internet => {
                let internet = self.internet().ok_or_else(|| io::Error::other("the internet is off here"))?;
                let to =
                    self.state().paired.get(&peer).and_then(|p| p.internet.as_ref()).and_then(peer_of).ok_or_else(
                        || io::Error::other("that computer hasn't said how to reach it over the internet"),
                    )?;
                internet.open(peer, &to, target, timeout.max(INTERNET_TIMEOUT))?
            }
        };
        tcp.set_nodelay(true)?;
        Ok(tcp)
    }

    /// Whether `id` can be dialed over the internet now.
    fn reachable_online(&self, st: &State, id: &DeviceId) -> bool {
        st.paired.get(id).is_some_and(|p| p.internet.is_some()) && lock(&self.internet).is_some()
    }

    /// Looks for paired computer `id` at their meeting point, and keeps how
    /// to reach it if it waits there; it then knows how to reach this one.
    fn meet(&self, id: DeviceId) -> io::Result<()> {
        let internet = self.internet().ok_or_else(|| io::Error::other("the internet is off here"))?;
        let shared = self.me.shared_secret(&id).ok_or_else(|| io::Error::other("that computer's ID isn't a key"))?;
        let theirs = internet.meet(id, &shared)?;
        self.learned(id, &theirs);
        Ok(())
    }

    /// Keeps how to reach paired computer `id` over the internet, as it
    /// said at their meeting point.
    fn learned(&self, id: DeviceId, theirs: &Peer) {
        if let Err(e) = self.state().paired.set_internet(&id, Some(addr_of(theirs))) {
            eprintln!("otherdesk: could not save how to reach a paired computer: {e}");
        }
        self.changed();
    }

    /// Never called with the state lock held: `notify` may read a snapshot.
    pub(crate) fn changed(&self) {
        (self.notify)(Event::Changed);
    }
}

impl State {
    /// Where to dial a paired computer: where discovery sees it, then where
    /// it last listened (discovery may have lost it with the network, and
    /// may not find it again soon).
    fn addrs_of(&self, id: &DeviceId) -> Vec<SocketAddr> {
        let mut addrs = self.found.get(id).map(|f| f.addrs.clone()).unwrap_or_default();
        if let Some(last) = self.last_addr.get(id)
            && !addrs.contains(last)
        {
            addrs.push(*last);
        }
        addrs
    }

    /// Where else paired computer `id` listened before, latest first: all
    /// there is after a restart, where discovery doesn't get through.
    fn saved_addrs_of(&self, id: &DeviceId) -> Vec<SocketAddr> {
        let near = self.addrs_of(id);
        let saved = self.paired.get(id).map(|p| p.addrs.as_slice()).unwrap_or_default();
        saved.iter().filter(|addr| !near.contains(addr)).copied().collect()
    }

    /// Where to dial computer `id` on the local network now, if it is
    /// paired, not connected and not being dialed. Its saved addresses are
    /// there once every [`SAVED_EVERY`], and kept as tried. `online` says
    /// whether the internet is on: it may then be dialed there even with
    /// nowhere to dial here, where it said, or at their meeting point when
    /// it is time to look there again.
    fn redial_due(&mut self, id: &DeviceId, online: bool) -> Option<Places> {
        if self.sessions.contains_key(id) || self.dialing.contains_key(id) {
            return None;
        }
        let paired = self.paired.get(id)?;
        let online = online && (paired.internet.is_some() || self.meeting_due(id));
        let near = self.addrs_of(id);
        let mut saved = self.saved_addrs_of(id);
        if self.tried_saved.get(id).is_some_and(|at| at.elapsed() < SAVED_EVERY) {
            saved.clear();
        }
        if near.is_empty() && saved.is_empty() && !online {
            return None;
        }
        if !saved.is_empty() {
            self.tried_saved.insert(*id, Instant::now());
        }
        Some(Places { near, saved })
    }

    /// [`State::redial_due`] for every paired computer.
    fn redials_due(&mut self, online: bool) -> Vec<(DeviceId, Places)> {
        let ids: Vec<DeviceId> = self.paired.iter().map(|(id, _)| id).collect();
        ids.into_iter().filter_map(|id| Some((id, self.redial_due(&id, online)?))).collect()
    }
}

impl State {
    /// Hangs up on whatever a dial of `id` under way reaches.
    fn cancel_dial(&mut self, id: &DeviceId) {
        self.wanted.remove(id);
        if let Some(dial) = self.dialing.remove(id) {
            dial.cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// Lets computer `id`, not paired, which connected here, begin agreeing on
    /// a code; or says how long it has to wait, for its turn or for a `place`
    /// to wait in. One the person here asked for needs neither, once.
    fn let_in_to_pair(&mut self, id: &DeviceId, place: bool, now: Instant) -> std::result::Result<(), Duration> {
        let asked = self.wanted.remove(id);
        if asked.is_none_or(|asked| now.saturating_duration_since(asked) >= WANTED_FOR) {
            if !place {
                return Err(ASK_AGAIN);
            }
            self.pace.check(now)?;
        }
        self.pace.begin(now);
        Ok(())
    }

    /// Forgets paired computer `id`, even when that can't be saved.
    fn forget(&mut self, id: &DeviceId) -> Result<()> {
        self.last_addr.remove(id);
        self.waking.remove(id);
        self.updates.remove(id);
        self.met.remove(id);
        self.tried_lan.remove(id);
        self.tried_saved.remove(id);
        self.problems.remove(id);
        self.paired.remove(id)
    }

    /// Says that computers updating for too long didn't make it; whether
    /// there were any.
    fn expire_updates(&mut self, now: Instant) -> bool {
        let mut expired = false;
        for (update, since) in self.updates.values_mut() {
            if let RemoteUpdate::Answered(UpdateReply::Started { to, .. }) = update
                && now.saturating_duration_since(*since) >= UPDATING_FOR
            {
                let why = format!("it didn't come back on Otherdesk {to}; someone there may have to allow it");
                *update = RemoteUpdate::Answered(UpdateReply::Refused(why));
                *since = now;
                expired = true;
            }
        }
        expired
    }

    /// Computer `id` connected, on the version it had; `gone` before, not
    /// just by another way. An update it said it started didn't happen, then,
    /// and a failure from a while ago is history. One said just now stays:
    /// both computers dial, so a second connection may follow at once.
    fn back_from_update(&mut self, id: &DeviceId, gone: bool, now: Instant) {
        let Some((update, since)) = self.updates.get_mut(id) else { return };
        match update {
            RemoteUpdate::Answered(UpdateReply::Started { from, .. }) if gone => {
                let why = format!("it came back still on Otherdesk {from}");
                *update = RemoteUpdate::Answered(UpdateReply::Refused(why));
                *since = now;
            }
            RemoteUpdate::Failed(_) | RemoteUpdate::Answered(UpdateReply::Refused(_))
                if now.saturating_duration_since(*since) >= FAILURE_SHOWN =>
            {
                self.updates.remove(id);
            }
            _ => {}
        }
    }

    /// Makes room for one more computer's version: of those neither paired
    /// nor connected, only so many are kept.
    fn make_room_for_version(&mut self, id: &DeviceId) {
        if self.versions.len() < MOST_VERSIONS || self.versions.contains_key(id) {
            return;
        }
        let passing =
            self.versions.keys().find(|k| !self.paired.contains(k) && !self.sessions.contains_key(k)).copied();
        if let Some(passing) = passing {
            self.versions.remove(&passing);
        }
    }

    /// Keeps what went wrong with `id`, if it is a computer that shows;
    /// whether that is news. That it is incompatible is told by its version
    /// instead, which changes when it updates.
    fn failed(&mut self, id: DeviceId, problem: Problem) -> bool {
        if matches!(problem, Problem::Incompatible { .. }) {
            return self.problems.remove(&id).is_some();
        }
        if !self.paired.contains(&id) && !self.found.contains_key(&id) {
            return false;
        }
        let news = self.problems.get(&id).is_none_or(|(before, _)| *before != problem);
        self.problems.insert(id, (problem, Instant::now()));
        news
    }

    /// Whether it is time to look for `id` at their meeting point again.
    fn meeting_due(&self, id: &DeviceId) -> bool {
        self.met.get(id).is_none_or(|at| at.elapsed() >= MEET_EVERY)
    }

    /// Where to try paired computer `id` on the local network now, when it
    /// is connected over the internet and may be on this network too:
    /// discovery sees it here, or it listened here when connected on it
    /// before. Each place is tried once every [`LAN_EVERY`]; somewhere new, at
    /// once. Kept as tried.
    fn lan_due(&mut self, id: &DeviceId) -> Option<Vec<SocketAddr>> {
        let over_internet =
            self.sessions.get(id).is_some_and(|s| s.phase == Phase::Connected && s.route == Route::Internet);
        if !over_internet {
            return None;
        }
        let mut addrs = self.addrs_of(id);
        addrs.extend(self.saved_addrs_of(id));
        if addrs.is_empty() {
            return None;
        }
        if self.tried_lan.get(id).is_some_and(|(at, tried)| at.elapsed() < LAN_EVERY && *tried == addrs) {
            return None;
        }
        self.tried_lan.insert(*id, (Instant::now(), addrs.clone()));
        Some(addrs)
    }

    /// [`State::lan_due`] for every computer connected over the internet.
    fn lans_due(&mut self) -> Vec<(DeviceId, Vec<SocketAddr>)> {
        let ids: Vec<DeviceId> = self.sessions.keys().copied().collect();
        ids.into_iter().filter_map(|id| Some((id, self.lan_due(&id)?))).collect()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("spawning a thread");
}

/// What an unknown computer said, no longer than anyone would read.
fn clipped(said: String) -> String {
    if said.len() <= MOST_LETTERS { said } else { said.chars().take(MOST_LETTERS).collect() }
}

/// A connection to run ([`run_connection`]).
#[derive(Default)]
struct Origin<'a> {
    /// This computer opened it.
    dialed: bool,
    /// The only computer that may be at the other end.
    expected: Option<DeviceId>,
    /// It came over the internet.
    internet: bool,
    /// The dial it was opened for, which may be called off.
    dial: Option<&'a Dial>,
    /// The place it takes until it proves to be a paired computer's.
    place: Option<Slot>,
}

fn complete_pairing(st: &mut State, id: DeviceId) {
    let Some(session) = st.sessions.get_mut(&id) else {
        return;
    };
    session.phase = Phase::Connected;
    let name = session.name.clone();
    let route = session.route;
    st.pace.confirmed();
    if let Err(e) = remember(st, id, name, route) {
        st.failed(id, Problem::NotSaved(e.to_string()));
    }
}

/// Keeps a paired computer, and where it listens on the local network.
fn remember(st: &mut State, id: DeviceId, name: String, route: Route) -> Result<()> {
    // Connected: awake.
    st.waking.remove(&id);
    let mut saved = st.paired.insert(id, name);
    if let Route::Lan(addr) = route {
        st.last_addr.insert(id, addr);
        saved = saved.and_then(|()| st.paired.remember_addr(&id, addr));
    }
    if let Err(e) = &saved {
        eprintln!("otherdesk: could not save the paired computer: {e}");
    }
    saved
}

/// What else goes with a paired computer that was forgotten, known here by
/// `names`: its drives, and the virtual desktop that showed it.
fn forgotten(inner: &Inner, id: DeviceId, names: Vec<String>) {
    inner.untie_desktops(id);
    crate::drives::unpaired(inner, id, names);
}

/// Advertises this computer and looks for others on the local network, if
/// it should and doesn't yet.
fn start_discovery(inner: &Arc<Inner>) -> Result<()> {
    let mut discovery = lock(&inner.discovery);
    if !inner.discovers || discovery.is_some() || inner.stopped.load(Ordering::SeqCst) {
        return Ok(());
    }
    let weak = Arc::downgrade(inner);
    *discovery = Some(Discovery::start(&inner.me, inner.port, move |found| {
        if let Some(inner) = weak.upgrade() {
            on_found(&inner, found);
        }
    })?);
    Ok(())
}

/// What [`Message::Internet`] carries for `peer`.
fn addr_of(peer: &Peer) -> InternetAddr {
    InternetAddr { key: DeviceId(peer.key).to_hex(), relay: peer.relay.clone() }
}

fn peer_of(addr: &InternetAddr) -> Option<Peer> {
    Some(Peer { key: DeviceId::from_hex(&addr.key)?.0, relay: addr.relay.clone() })
}

/// Starts (or restarts, or stops) reaching paired computers over the
/// internet, as the settings say.
fn start_internet(inner: &Arc<Inner>) {
    let old = lock(&inner.internet).take();
    if let Some(old) = old {
        old.close();
    }
    *lock(&inner.internet_error) = None;
    let servers = match Servers::parse(inner.settings().internet.as_deref()) {
        Ok(Some(servers)) => servers,
        Ok(None) => return,
        Err(why) => {
            *lock(&inner.internet_error) = Some(why);
            return;
        }
    };
    let known = Arc::downgrade(inner);
    let runs = Arc::downgrade(inner);
    let told = Arc::downgrade(inner);
    let meets = Arc::downgrade(inner);
    let handlers = Handlers {
        device_of: Box::new(move |key| {
            let inner = known.upgrade()?;
            let hex = DeviceId(*key).to_hex();
            let st = inner.state();
            st.paired.iter().find(|(_, p)| p.internet.as_ref().is_some_and(|a| a.key == hex)).map(|(id, _)| id)
        }),
        incoming: Box::new(move |device, tcp| {
            if let Some(inner) = runs.upgrade() {
                let _ = run_connection(
                    &inner,
                    tcp,
                    Origin { expected: Some(device), internet: true, ..Default::default() },
                );
            }
        }),
        screen_port: crate::screen::screen_port(inner.me.id),
        met: Box::new(move |device, theirs| {
            if let Some(inner) = meets.upgrade() {
                inner.learned(device, &theirs);
            }
        }),
        changed: Box::new(move || {
            if let Some(inner) = told.upgrade() {
                inner.changed();
            }
        }),
    };
    let bind = *lock(&inner.internet_bind);
    let proxies = lock(&inner.internet_proxies).clone();
    match Internet::start(&inner.me, servers, bind, proxies, handlers) {
        Ok(internet) => *lock(&inner.internet) = Some(internet),
        Err(e) => {
            eprintln!("otherdesk: can't reach the internet: {e}");
            *lock(&inner.internet_error) = Some(e.to_string());
        }
    }
    wait_at_meeting_points(inner);
}

/// Waits at their meeting points for the paired computers that haven't said
/// how to reach them over the internet and aren't connected, and for no
/// others: one that connects says, and is no longer waited for.
fn wait_at_meeting_points(inner: &Inner) {
    let Some(internet) = inner.internet() else { return };
    let unknown: Vec<DeviceId> = {
        let st = inner.state();
        st.paired
            .iter()
            .filter(|(id, p)| p.internet.is_none() && !st.sessions.contains_key(id))
            .map(|(id, _)| id)
            .collect()
    };
    internet.wait_for(&unknown, |id| inner.me.shared_secret(id));
}

/// What a paired computer is told once connected: whether it may open
/// this one's drives, how to wake this one up and how to reach it over the
/// internet.
fn greet(inner: &Inner, outbox: &Outbox) {
    outbox.send(Message::Drives(inner.settings().share_drives));
    let macs = otherdesk_platform::mac_addresses();
    if !macs.is_empty() {
        outbox.send(Message::Macs(macs));
    }
    outbox.send(Message::Internet(Some(inner.internet_addr())));
}

/// Sends the other computer a `Ping`, timing it, unless one still waits to
/// be sent.
fn ping(session: &mut Session) {
    if session.outbox.send(Message::Ping) {
        session.round_trips.sent(Instant::now());
    }
}

fn accept_loop(listener: TcpListener, inner: Weak<Inner>) {
    for tcp in listener.incoming() {
        let Some(node) = inner.upgrade() else { return };
        if node.stopped.load(Ordering::SeqCst) {
            return;
        }
        let Ok(tcp) = tcp else { continue };
        let Some(place) = tcp.peer_addr().ok().and_then(|from| node.arriving.take(from.ip())) else {
            // Hung up on: too many are arriving.
            continue;
        };
        spawn("otherdesk-peer", move || {
            let _ = run_connection(&node, tcp, Origin { place: Some(place), ..Default::default() });
        });
    }
}

fn upkeep_loop(inner: Weak<Inner>) {
    for round in 1u32.. {
        std::thread::sleep(PING_EVERY);
        let Some(node) = inner.upgrade() else { return };
        if node.stopped.load(Ordering::SeqCst) {
            return;
        }
        if round.is_multiple_of(DISCOVERY_ROUNDS) {
            // Already said why it can't, when it started.
            let _ = start_discovery(&node);
        }
        node.tidy();
        wait_at_meeting_points(&node);
        let online = node.internet().is_some();
        let (to_dial, closer) = {
            let mut st = node.state();
            st.sessions.values_mut().for_each(ping);
            (st.redials_due(online), st.lans_due())
        };
        for (id, places) in to_dial {
            dial(&node, Some(id), places);
        }
        for (id, addrs) in closer {
            dial_lan(&node, id, addrs);
        }
    }
}

/// Sends whatever the user copies to every paired computer that is connected.
fn clipboard_loop(inner: Weak<Inner>) {
    loop {
        std::thread::sleep(CLIPBOARD_POLL);
        let Some(node) = inner.upgrade() else { return };
        if node.stopped.load(Ordering::SeqCst) {
            return;
        }
        let Some(clipboard) = &node.clipboard else {
            return;
        };
        let peers: Vec<(String, Arc<Outbox>)> = node
            .state()
            .sessions
            .values()
            .filter(|s| s.phase == Phase::Connected)
            .map(|s| (s.name.clone(), s.outbox.clone()))
            .collect();
        let content = match clipboard.poll(!peers.is_empty(), &node.settings()) {
            None => continue,
            Some(Polled::Share(content)) => content,
            Some(Polled::Refused { what, why }) => {
                node.state().last_clip = Some(ClipboardActivity {
                    what,
                    from: None,
                    to: Vec::new(),
                    refused: Some(why),
                    at: Instant::now(),
                });
                node.changed();
                continue;
            }
        };
        let what = Copied::of(&content);
        let frame = match encode_frame(&Message::Clipboard(content)) {
            Ok(f) => Arc::new(f),
            Err(e) => {
                eprintln!("otherdesk: not sharing {what}: {e}");
                continue;
            }
        };
        for (_, outbox) in &peers {
            outbox.send_copy(frame.clone());
        }
        node.state().last_clip = Some(ClipboardActivity {
            what,
            from: None,
            to: peers.into_iter().map(|(name, _)| name).collect(),
            refused: None,
            at: Instant::now(),
        });
        node.changed();
    }
}

fn on_found(inner: &Arc<Inner>, found: Found) {
    let online = inner.internet().is_some();
    let (dial_now, closer) = {
        let mut st = inner.state();
        match found {
            Found::Up { id, name, addrs, fullname, protocol } => {
                // It updated since it last said.
                if protocol.is_some_and(|now| st.versions.get(&id).is_some_and(|v| v.protocol != now))
                    && !st.sessions.contains_key(&id)
                {
                    st.versions.remove(&id);
                }
                st.found.insert(id, FoundComputer { name, addrs, fullname, protocol });
                // Connected over the internet, and here on this network too.
                let closer = st.lan_due(&id).map(|addrs| (id, addrs));
                (st.redial_due(&id, online).map(|places| (id, places)), closer)
            }
            Found::Down { fullname } => {
                st.found.retain(|_, f| f.fullname != fullname);
                (None, None)
            }
        }
    };
    if let Some((id, places)) = dial_now {
        dial(inner, Some(id), places);
    }
    if let Some((id, addrs)) = closer {
        dial_lan(inner, id, addrs);
    }
    inner.changed();
}

/// Tries each address in turn on a background thread; the first where `id`
/// (or anyone, with `None`) answers becomes the connection. A paired computer
/// that isn't at the near ones is dialed over the internet, and at the saved
/// ones: those last, so that old addresses don't hold up the internet, unless
/// this computer can't use it.
fn dial(inner: &Arc<Inner>, id: Option<DeviceId>, places: impl Into<Places>) {
    let Places { near, saved } = places.into();
    let this = Dial {
        number: inner.next_serial.fetch_add(1, Ordering::SeqCst),
        cancelled: Arc::default(),
        begun: Arc::default(),
    };
    if let Some(id) = id {
        let shows = {
            let mut st = inner.state();
            st.dialing.insert(id, this.clone());
            !st.paired.contains(&id)
        };
        // A paired computer dialed again looks the same meanwhile.
        if shows {
            inner.changed();
        }
    }
    let inner = inner.clone();
    spawn("otherdesk-dial", move || {
        let over = || this.cancelled() || inner.stopped.load(Ordering::SeqCst);
        // An address that answers may still be the wrong machine (another
        // network's 192.168.0.x, a computer that took its address since, or
        // ourselves); then try the next.
        let at = |addr: &SocketAddr, within: Duration| {
            TcpStream::connect_timeout(addr, within)
                .map_err(Error::from)
                .and_then(|tcp| {
                    let dial = Some(&this);
                    run_connection(&inner, tcp, Origin { dialed: true, expected: id, dial, ..Default::default() })
                })
                .map_err(|e| Problem::of(&e))
        };
        let at_near = || {
            let mut problem = Problem::Unreachable;
            for addr in &near {
                if over() || this.begun() {
                    break;
                }
                match at(addr, CONNECT_TIMEOUT) {
                    Ok(()) => return Ok(()),
                    Err(e) => problem = problem.or(e),
                }
            }
            Err(problem)
        };
        // Whether the internet may be of use now: it is on, and its relay
        // isn't out of reach.
        let online = || inner.internet().is_some_and(|internet| !matches!(internet.reach(), Reach::Failing(_)));
        let internet_first = online();
        let at_saved = || {
            let mut problem = Problem::Unreachable;
            // Discovery sees it somewhere else meanwhile: dialed there next.
            let seen = || id.is_some_and(|id| inner.state().addrs_of(&id).iter().any(|addr| !near.contains(addr)));
            for addr in &saved {
                // And once the internet is back, it comes first again.
                if over() || this.begun() || seen() || (!internet_first && online()) {
                    break;
                }
                match at(addr, SAVED_TIMEOUT) {
                    Ok(()) => return Ok(()),
                    // To be expected of an old address: nothing to tell.
                    Err(Problem::DifferentComputer) => {}
                    Err(e) => problem = problem.or(e),
                }
            }
            Err(problem)
        };
        let at_internet = || match id {
            Some(id) if !over() && !this.begun() => dial_online(&inner, id, &this),
            _ => Err(Problem::Unreachable),
        };
        let mut ways: [&dyn Fn() -> std::result::Result<(), Problem>; 3] = [&at_near, &at_saved, &at_internet];
        if internet_first {
            ways.swap(1, 2);
        }
        let mut connected = false;
        let mut problem = Problem::Unreachable;
        for way in ways {
            match way() {
                Ok(()) => {
                    connected = true;
                    break;
                }
                Err(e) => problem = problem.or(e),
            }
        }
        let failed = (!connected && !over()).then_some(problem);
        if let (None, Some(problem)) = (id, &failed) {
            // No computer to say it of.
            eprintln!("otherdesk: can't connect to {}: {problem}", near[0]);
        }
        // Unless a newer dial marked it since (this one's connection was
        // made, and ended): that one takes it away when it's done.
        if let Some(id) = id {
            let mut st = inner.state();
            let mut shows = failed.is_some_and(|problem| st.failed(id, problem));
            if st.dialing.get(&id).is_some_and(|dial| dial.number == this.number) {
                st.dialing.remove(&id);
                shows |= !st.paired.contains(&id);
            }
            drop(st);
            if shows {
                inner.changed();
            }
        }
    });
}

/// Tries paired computer `id`, connected over the internet, at `addrs` on
/// the local network, on a background thread. A connection there takes the
/// place of the one over the internet, on both computers (see
/// [`run_connection`]): the local network is faster, and goes on working
/// when the internet doesn't.
fn dial_lan(inner: &Arc<Inner>, id: DeviceId, addrs: Vec<SocketAddr>) {
    let inner = inner.clone();
    spawn("otherdesk-dial", move || {
        // Not any more once it is unpaired, too.
        let over_internet = || {
            inner.state().sessions.get(&id).is_some_and(|s| s.route == Route::Internet)
                && !inner.stopped.load(Ordering::SeqCst)
        };
        for addr in addrs {
            if !over_internet() {
                return;
            }
            let Ok(tcp) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
                continue;
            };
            if !over_internet() {
                return;
            }
            // Another network's computer at that address, say: the next.
            if run_connection(&inner, tcp, Origin { dialed: true, expected: Some(id), ..Default::default() }).is_ok() {
                return;
            }
        }
    });
}

/// Dials paired computer `id` over the internet, where it said it is. When
/// it never said, or answers there that it doesn't know this computer, the
/// two say it at their meeting point first, if it waits there. `Ok` once
/// they connected, however that ended.
fn dial_online(inner: &Arc<Inner>, id: DeviceId, dial: &Dial) -> std::result::Result<(), Problem> {
    let answered =
        || Origin { dialed: true, expected: Some(id), internet: true, dial: Some(dial), ..Default::default() };
    let mut problem = Problem::Unreachable;
    if inner.internet().is_none() {
        return Err(problem);
    }
    let knows = match inner.state().paired.get(&id) {
        Some(paired) => paired.internet.is_some(),
        None => return Err(problem),
    };
    if knows {
        match inner.open(id, Route::Internet, Target::Main, INTERNET_TIMEOUT) {
            // It answered, and then: connected (until now), or turned away.
            Ok(tcp) => match run_connection(inner, tcp, answered()) {
                Ok(()) => return Ok(()),
                Err(e) => problem = Problem::of(&e),
            },
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
            // No answer: not there now.
            Err(_) => return Err(problem),
        }
    }
    {
        let mut st = inner.state();
        if !st.meeting_due(&id) {
            return Err(problem);
        }
        st.met.insert(id, Instant::now());
    }
    if inner.meet(id).is_ok()
        && !inner.stopped.load(Ordering::SeqCst)
        && let Ok(tcp) = inner.open(id, Route::Internet, Target::Main, INTERNET_TIMEOUT)
    {
        return run_connection(inner, tcp, answered()).map_err(|e| problem.or(Problem::of(&e)));
    }
    Err(problem)
}

/// Handshake, hello, then reads until the connection ends. Runs on the
/// connection's own thread. Errors only when the connection never got set up
/// (or a computer other than the one expected answered); once it has, it
/// returns `Ok` however it ends.
fn run_connection(inner: &Arc<Inner>, tcp: TcpStream, origin: Origin) -> Result<()> {
    let Origin { dialed, expected, internet, dial, mut place } = origin;
    let deadline = Instant::now() + SETUP_TIMEOUT;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let remote_ip = tcp.peer_addr()?.ip();
    let mut ch = secure::set_up(tcp, &inner.me, dialed, deadline)?;
    let remote = ch.remote;
    if expected.is_some_and(|e| e != remote) {
        return Err(Error::DifferentComputer);
    }

    if inner.screen_host {
        inner.reload();
    }
    let trusted_here = inner.state().paired.contains(&remote);
    if trusted_here {
        // Not a stranger: strangers have its place.
        place = None;
    }
    write_message(&mut ch.writer, &hello(inner, trusted_here))?;
    let first = read_message_within(&mut ch.reader, || MAX_STRANGER_FRAME_BYTES)?;
    if !matches!(first, Message::Hello { .. }) {
        ch.reader.no_deadline(HANDSHAKE_TIMEOUT)?;
    }
    let (name, trusted_there, port) = match first {
        // The screen host only shows the screen, and updates Otherdesk.
        msg if inner.screen_host && !matches!(msg, Message::Watch { .. } | Message::Listen(_) | Message::Update) => {
            return Err(Error::Protocol);
        }
        Message::Hello { version, name, trusted, port, app } => {
            record_version(inner, remote, version, app);
            if version != PROTOCOL_VERSION {
                return Err(Error::Version(version));
            }
            (clipped(name), trusted, port)
        }
        // A paired computer asking this one to update, whatever version
        // either runs.
        Message::Update if !dialed => {
            serve_update(inner, remote, ch);
            return Ok(());
        }
        // A paired computer pasting files we offered.
        Message::Fetch { offer, index, offset } if !dialed => {
            serve_file(inner, remote, ch, offer, index, offset);
            return Ok(());
        }
        // Only the authenticated peer that owns the live Watch may attach.
        Message::Listen(serial) if !dialed && trusted_here && inner.settings().share_screen => {
            ch.reader.tcp().set_write_timeout(Some(Duration::from_millis(500)))?;
            let link = inner.state().audio_links.remove(&(remote, serial)).ok_or(Error::Protocol)?;
            link.try_send(ch.writer).map_err(|_| Error::Protocol)?;
            return Ok(());
        }
        // A paired computer showing our screen.
        Message::Watch { width, height, quality, in_flight, codecs, match_screen, sound, places, adaptive, tuning }
            if !dialed =>
        {
            if tuning.is_none() {
                write_message(
                    &mut ch.writer,
                    &Message::ScreenError(format!(
                        "incompatible Otherdesk; update both computers to protocol {PROTOCOL_VERSION}"
                    )),
                )?;
                return Ok(());
            }
            let request = crate::screen::Request {
                most: (u32::from(width), u32::from(height)),
                quality,
                in_flight,
                codecs,
                match_screen,
                sound,
                places,
                adaptive,
                tuning,
            };
            crate::screen::serve(inner, remote, ch, request);
            return Ok(());
        }
        // A paired computer opening our drives.
        Message::OpenDrives if !dialed => {
            crate::drives::serve(inner, remote, ch);
            return Ok(());
        }
        _ => return Err(Error::Protocol),
    };
    // It waits to be paired with once there is a code, for as long as people
    // take: in a place for that, not in one for connections being set up.
    let mut asking = None;
    let code = if trusted_here && trusted_there {
        None
    } else {
        if !dialed {
            asking = inner.asking.take(remote_ip);
            // One paired here, which forgot this computer, isn't a stranger.
            if !trusted_here && let Err(wait) = inner.state().let_in_to_pair(&remote, asking.is_some(), Instant::now())
            {
                let seconds = u32::try_from(wait.as_secs()).unwrap_or(u32::MAX).saturating_add(1);
                write_message(&mut ch.writer, &Message::PairLater { seconds })?;
                return Err(Error::PairLater(seconds));
            }
        }
        let begins = || {
            if let Some(dial) = dial {
                dial.begun.store(true, Ordering::SeqCst);
            }
            if !trusted_here {
                let mut st = inner.state();
                st.wanted.remove(&remote);
                st.pace.begin(Instant::now());
            }
        };
        // Before any of this connection shows, and still by the deadline.
        Some(pairing::agree(&mut ch, dialed, begins)?)
    };
    ch.reader.no_deadline(IDLE_TIMEOUT)?;
    let route = if internet { Route::Internet } else { Route::Lan(SocketAddr::new(remote_ip, port)) };
    drop(place);

    let serial = inner.next_serial.fetch_add(1, Ordering::SeqCst);
    let initiator = if dialed { inner.me.id } else { remote };
    let outbox = Closing(Outbox::start(ch.writer)?);
    let mut names_gone = None;
    let pairing = {
        let mut st = inner.state();
        // Unpaired here since this side said hello, or cancelled: this
        // connection doesn't bring it back.
        let unpaired = trusted_here && !st.paired.contains(&remote);
        if unpaired || dial.is_some_and(Dial::cancelled) {
            drop(st);
            outbox.finish(if unpaired { Message::Unpair } else { Message::PairReject });
            return Err(Error::Cancelled);
        }
        // Only the dial this is: another one still under way may yet reach
        // the computer, and has to hear when it is called off.
        if let Some(dial) = dial
            && st.dialing.get(&remote).is_some_and(|under_way| under_way.number == dial.number)
        {
            st.dialing.remove(&remote);
        }
        let gone = !st.sessions.contains_key(&remote);
        if let Some(existing) = st.sessions.get(&remote) {
            // On the local network now, connected over the internet before:
            // both keep the local network's. Otherwise both sides dialed at
            // once: both keep the one the lower ID dialed.
            let closer = matches!(route, Route::Lan(_)) && existing.route == Route::Internet;
            let preferred = inner.me.id.min(remote);
            if !closer && existing.initiator == preferred && initiator != preferred {
                return Ok(());
            }
            existing.outbox.close();
        }
        if code.is_none() {
            st.back_from_update(&remote, gone, Instant::now());
        }
        st.problems.remove(&remote);
        let phase = if let Some(code) = code {
            // One side forgot the other: start over on both.
            if trusted_here {
                names_gone = Some(names_of(&st, remote));
                if let Err(e) = st.forget(&remote) {
                    eprintln!("otherdesk: could not save that a computer is no longer paired: {e}");
                }
            }
            Phase::Pairing { code, here: false, there: false }
        } else {
            // Said where it is done; and it is tried again.
            let _ = remember(&mut st, remote, name.clone(), route);
            Phase::Connected
        };
        let mut session = Session {
            serial,
            name: name.clone(),
            initiator,
            outbox: outbox.clone(),
            phase,
            route,
            round_trips: RoundTrips::default(),
        };
        // Times it at once, rather than at the next round of pings.
        ping(&mut session);
        st.sessions.insert(remote, session);
        matches!(phase, Phase::Pairing { .. })
    };
    if let Some(names) = names_gone {
        forgotten(inner, remote, names);
    }
    inner.changed();
    if pairing && !dialed {
        (inner.notify)(Event::PairingRequested { id: remote, name });
    }
    if !pairing {
        greet(inner, &outbox);
    }

    // Ends on disconnect, timeout, a garbled message, or the other side
    // leaving; all of them just close the connection.
    let _ = read_loop(inner, remote, serial, &outbox, &mut ch.reader, asking);

    outbox.unread();
    {
        let mut st = inner.state();
        if st.sessions.get(&remote).is_some_and(|s| s.serial == serial)
            && let Some(ended) = st.sessions.remove(&remote)
            && matches!(ended.phase, Phase::Pairing { .. })
        {
            st.failed(remote, Problem::Interrupted);
        }
    }
    crate::drives::forget(inner, remote, Some(serial));
    inner.changed();
    Ok(())
}

/// A connection's outbox, closed when the thread running the connection is
/// done with it, whichever way, or once a last word is said.
struct Closing(Arc<Outbox>);

impl std::ops::Deref for Closing {
    type Target = Arc<Outbox>;

    fn deref(&self) -> &Arc<Outbox> {
        &self.0
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.0.unread();
    }
}

fn read_loop(
    inner: &Arc<Inner>,
    remote: DeviceId,
    serial: u64,
    outbox: &Outbox,
    reader: &mut SecureReader,
    mut asking: Option<Slot>,
) -> Result<()> {
    // Asked again with every message: the person here may confirm at any
    // time, and what comes next may then be a big one.
    let connected =
        || inner.state().sessions.get(&remote).is_some_and(|s| s.serial == serial && s.phase == Phase::Connected);
    loop {
        if asking.is_some() && connected() {
            asking = None;
        }
        let most = || if connected() { MAX_FRAME_BYTES } else { MAX_STRANGER_FRAME_BYTES };
        let msg = match read_message_within(reader, most) {
            Ok(m) => m,
            Err(e) if e.is_disconnect() => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        match msg {
            Message::Ping => {
                outbox.send(Message::Pong);
            }
            Message::Pong => {
                let timed = inner
                    .state()
                    .sessions
                    .get_mut(&remote)
                    .filter(|s| s.serial == serial)
                    .is_some_and(|s| s.round_trips.answered(Instant::now()));
                if timed {
                    inner.changed();
                }
            }
            Message::PairConfirm => {
                let paired = {
                    let mut st = inner.state();
                    let Some(session) = st.sessions.get_mut(&remote).filter(|s| s.serial == serial) else {
                        return Ok(());
                    };
                    match session.phase {
                        Phase::Pairing { code, here, .. } => {
                            session.phase = Phase::Pairing { code, here, there: true };
                            if here {
                                complete_pairing(&mut st, remote);
                            }
                            here
                        }
                        Phase::Connected => false,
                    }
                };
                if paired {
                    greet(inner, outbox);
                }
                inner.changed();
            }
            Message::Drives(open) => crate::drives::offered(inner, remote, serial, open),
            Message::Macs(mut macs) => {
                macs.truncate(8);
                let mut st = inner.state();
                if st.sessions.get(&remote).is_some_and(|s| s.serial == serial && s.phase == Phase::Connected)
                    && let Err(e) = st.paired.set_macs(&remote, macs)
                {
                    eprintln!("otherdesk: could not save how to wake a paired computer: {e}");
                }
            }
            Message::Internet(addr) => {
                let addr = addr.filter(|a| peer_of(a).is_some());
                let mut st = inner.state();
                if !st.sessions.get(&remote).is_some_and(|s| s.serial == serial && s.phase == Phase::Connected) {
                    continue;
                }
                let knew = st.paired.get(&remote).is_some_and(|p| p.internet.is_some());
                if let Err(e) = st.paired.set_internet(&remote, addr) {
                    eprintln!("otherdesk: could not save how to reach a paired computer: {e}");
                }
                let knows = st.paired.get(&remote).is_some_and(|p| p.internet.is_some());
                drop(st);
                // Whether it can be reached over the internet shows.
                if knew != knows {
                    inner.changed();
                }
            }
            Message::PairReject => {
                let mut st = inner.state();
                let pairing = |s: &Session| s.serial == serial && matches!(s.phase, Phase::Pairing { .. });
                if st.sessions.get(&remote).is_some_and(pairing) {
                    st.sessions.remove(&remote);
                    st.failed(remote, Problem::Declined);
                }
                return Ok(());
            }
            Message::Unpair => {
                let names = {
                    let mut st = inner.state();
                    let names = names_of(&st, remote);
                    if let Err(e) = st.forget(&remote) {
                        eprintln!("otherdesk: could not save that a computer is no longer paired: {e}");
                    }
                    names
                };
                forgotten(inner, remote, names);
                return Ok(());
            }
            Message::Clipboard(content) => {
                // Only from paired computers, and only if we share ours.
                let Some(clipboard) = &inner.clipboard else {
                    continue;
                };
                let name = match inner.state().sessions.get(&remote) {
                    Some(s) if s.serial == serial && s.phase == Phase::Connected => s.name.clone(),
                    _ => continue,
                };
                let what = Copied::of(&content);
                let activity = |refused| ClipboardActivity {
                    what,
                    from: Some(name.clone()),
                    to: Vec::new(),
                    refused,
                    at: Instant::now(),
                };
                if let Copied::Files { bytes, .. } = what
                    && let Some(why) = inner.settings().refuse_files(bytes)
                {
                    inner.state().last_clip = Some(activity(Some(why)));
                    inner.changed();
                    continue;
                }
                let source = |offer| -> Arc<dyn FileSource> {
                    Arc::new(PeerFiles { node: Arc::downgrade(inner), peer: remote, offer })
                };
                match clipboard.apply(content, source) {
                    Ok(()) => {
                        inner.state().last_clip = Some(activity(None));
                        inner.changed();
                    }
                    Err(e) => eprintln!("otherdesk: could not paste {what} from {name}: {e}"),
                }
            }
            // The code is settled: there is no other one on this connection.
            Message::PairCommit(_) | Message::PairNonce(_) | Message::PairLater { .. } => return Err(Error::Protocol),
            // Input and focus come in later steps; the rest only start a
            // connection or belong to file transfers.
            Message::Hello { .. }
            | Message::Input(_)
            | Message::Focus(_)
            | Message::Fetch { .. }
            | Message::FileStart { .. }
            | Message::FileError(_)
            | Message::Watch { .. }
            | Message::ScreenStart
            | Message::ScreenReady(_)
            | Message::Listen(_)
            | Message::Visible(_)
            | Message::FrameDone { .. }
            | Message::ScreenError(_)
            | Message::Keyframe
            | Message::Shown
            | Message::ShowMonitor(_)
            | Message::OpenDrives
            | Message::DrivesStart
            | Message::DrivesError(_)
            | Message::Thumbnails(_)
            | Message::Sound(_)
            | Message::Update
            | Message::Updating(_) => {}
        }
    }
}

pub(crate) fn hello(inner: &Inner, trusted: bool) -> Message {
    Message::Hello {
        version: PROTOCOL_VERSION,
        name: inner.me.name.clone(),
        trusted,
        port: inner.port,
        app: Some(crate::VERSION.to_owned()),
    }
}

/// Keeps which Otherdesk `id` runs, as its `Hello` said.
fn record_version(inner: &Inner, id: DeviceId, protocol: u16, app: Option<String>) {
    let version = PeerVersion { protocol, app: app.map(clipped) };
    let changed = {
        let mut st = inner.state();
        let another = st.versions.get(&id).is_some_and(|before| before.app != version.app);
        let arrived = match st.updates.get(&id).map(|(update, _)| update) {
            // Back on the version it was asked to update to, or on a newer
            // one still.
            Some(RemoteUpdate::Answered(UpdateReply::Started { from, to })) => {
                version.app.as_ref().is_some_and(|now| now == to || now != from)
            }
            // It updated after all.
            Some(RemoteUpdate::Failed(_) | RemoteUpdate::Answered(UpdateReply::Refused(_))) => another,
            _ => false,
        };
        if arrived {
            st.updates.remove(&id);
        }
        st.make_room_for_version(&id);
        st.versions.insert(id, version.clone()).as_ref() != Some(&version) || arrived
    };
    if changed {
        inner.changed();
    }
}

/// Every way to reach paired computer `id`, best first: how it is
/// connected, then where it listens on the local network, then the
/// internet.
fn routes_to(inner: &Inner, id: DeviceId) -> Vec<Route> {
    let st = inner.state();
    let mut routes = Vec::new();
    if let Some(s) = st.sessions.get(&id).filter(|s| s.phase == Phase::Connected) {
        routes.push(s.route);
    }
    for addr in st.addrs_of(&id).into_iter().chain(st.saved_addrs_of(&id)) {
        if !routes.contains(&Route::Lan(addr)) {
            routes.push(Route::Lan(addr));
        }
    }
    if inner.reachable_online(&st, &id) && !routes.contains(&Route::Internet) {
        routes.push(Route::Internet);
    }
    routes
}

/// [`Node::update_remote`]: its service (screen host), then its Otherdesk,
/// on each way to reach it, until one answers.
fn ask_update(inner: &Arc<Inner>, id: DeviceId) -> Result<UpdateReply> {
    let routes = routes_to(inner, id);
    let mut refused = None;
    let mut failed = Error::NotFound;
    for route in routes {
        for target in [Target::Screen, Target::Main] {
            match ask_update_at(inner, id, route, target) {
                // The service may not update (a copy setup didn't
                // install, say) where the app would: ask it too.
                Ok(reply @ UpdateReply::Refused(_)) if target == Target::Screen => refused = Some(reply),
                Ok(reply) => return Ok(reply),
                Err(e) => failed = e,
            }
        }
        if let Some(reply) = refused.take() {
            return Ok(reply);
        }
    }
    Err(failed)
}

/// Asks `id` to update over one connection, to its Otherdesk or its
/// screen host.
fn ask_update_at(inner: &Arc<Inner>, id: DeviceId, route: Route, target: Target) -> Result<UpdateReply> {
    let tcp = inner.open(id, route, target, CONNECT_TIMEOUT)?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut ch = secure::connect(tcp, &inner.me)?;
    if ch.remote != id {
        return Err(Error::DifferentComputer);
    }
    write_message(&mut ch.writer, &Message::Update)?;
    // Any version's: telling them apart is the point.
    match read_message(&mut ch.reader)? {
        Message::Hello { version, app, .. } => record_version(inner, id, version, app),
        _ => return Err(Error::Protocol),
    }
    ch.reader.tcp().set_read_timeout(Some(UPDATE_TIMEOUT))?;
    match read_message(&mut ch.reader) {
        Ok(Message::Updating(reply)) => Ok(reply),
        Ok(_) => Err(Error::Protocol),
        // It hung up on a request it doesn't know.
        Err(e) if e.is_disconnect() => Err(Error::TooOldToUpdate),
        Err(e) => Err(e.into()),
    }
}

/// Answers a paired computer asking this one to update, on the connection
/// it opened for that, then closes it.
fn serve_update(inner: &Arc<Inner>, remote: DeviceId, mut ch: secure::Channel) {
    let name = inner.state().paired.get(&remote).map(|p| p.name.clone());
    let reply = match (name, &inner.updater) {
        (None, _) => UpdateReply::Refused("this computer isn't paired with that one".into()),
        (Some(_), None) => UpdateReply::Refused("this Otherdesk doesn't update itself".into()),
        (Some(name), Some(updater)) => {
            eprintln!("otherdesk: {name} asked for the newest Otherdesk");
            updater(&name)
        }
    };
    let _ = write_message(&mut ch.writer, &Message::Updating(reply));
    let _ = ch.writer.flush();
    ch.writer.shutdown();
}

/// Sends one file a paired computer is pasting, on the connection it opened
/// for it, then closes it.
fn serve_file(inner: &Arc<Inner>, remote: DeviceId, mut ch: secure::Channel, offer: u64, index: u32, offset: u64) {
    let allowed = || {
        if !inner.state().paired.contains(&remote) {
            return Err("this computer isn't paired");
        }
        if !inner.settings().share_files {
            return Err("files are turned off on that computer");
        }
        Ok(())
    };
    let opened = (|| -> std::result::Result<(File, Offered), String> {
        allowed()?;
        let offered = inner
            .clipboard
            .as_ref()
            .and_then(|c| c.offered(offer, index))
            .ok_or("that file is no longer on the clipboard")?;
        let file = offered.open()?;
        if offset > offered.size() {
            return Err("the file isn't that long".into());
        }
        Ok((file, offered))
    })();
    let (mut file, offered) = match opened {
        Ok(o) => o,
        Err(e) => {
            let _ = write_message(&mut ch.writer, &Message::FileError(e));
            return;
        }
    };
    let len = offered.size() - offset;
    if write_message(&mut ch.writer, &Message::FileStart { len }).is_err() {
        return;
    }
    // Explorer may pause between reads (asking whether to replace a file,
    // say): give it time.
    let _ = ch.reader.tcp().set_write_timeout(Some(FILE_TIMEOUT));
    // If this fails, fewer bytes than promised tell the other side.
    let _ = crate::files::send(&mut file, &offered, offset, &mut ch.writer, || allowed().is_ok());
    let _ = ch.writer.flush();
    ch.writer.shutdown();
}

/// Files another computer offered, fetched from it as they are pasted here.
struct PeerFiles {
    node: Weak<Inner>,
    peer: DeviceId,
    offer: u64,
}

impl FileSource for PeerFiles {
    fn open(&self, index: usize, offset: u64) -> std::io::Result<Box<dyn Read + Send>> {
        let fail = |what: &str| std::io::Error::other(what.to_owned());
        let inner = self.node.upgrade().ok_or_else(|| fail("Otherdesk is shutting down"))?;
        let route = inner
            .state()
            .sessions
            .get(&self.peer)
            .filter(|s| s.phase == Phase::Connected)
            .map(|s| s.route)
            .ok_or_else(|| fail("the computer the files came from isn't connected"))?;
        let tcp = inner.open(self.peer, route, Target::Main, CONNECT_TIMEOUT)?;
        tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let mut ch = secure::connect(tcp, &inner.me).map_err(|e| fail(&e.to_string()))?;
        if ch.remote != self.peer {
            return Err(fail("a different computer answered"));
        }
        let index = u32::try_from(index).map_err(|_| fail("no such file"))?;
        let proto = |e: otherdesk_proto::ProtoError| fail(&e.to_string());
        write_message(&mut ch.writer, &Message::Fetch { offer: self.offer, index, offset }).map_err(proto)?;
        match read_message(&mut ch.reader).map_err(proto)? {
            Message::Hello { version, .. } if version == PROTOCOL_VERSION => {}
            _ => return Err(fail("the other computer answered something unexpected")),
        }
        let len = match read_message(&mut ch.reader).map_err(proto)? {
            Message::FileStart { len } => len,
            Message::FileError(e) => return Err(fail(&e)),
            _ => return Err(fail("the other computer answered something unexpected")),
        };
        ch.reader.tcp().set_read_timeout(Some(FILE_TIMEOUT))?;
        Ok(Box::new(Incoming { reader: ch.reader, _writer: ch.writer, left: len }))
    }
}

/// The bytes of one file arriving; an error if the connection ends early.
struct Incoming {
    reader: SecureReader,
    /// Kept so the connection stays open while reading.
    _writer: SecureWriter,
    left: u64,
}

impl Read for Incoming {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.reader.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// The names computer `id` is known by here: as paired, and as connected.
fn names_of(st: &State, id: DeviceId) -> Vec<String> {
    let mut names: Vec<String> = st.paired.get(&id).map(|p| p.name.clone()).into_iter().collect();
    if let Some(s) = st.sessions.get(&id).filter(|s| !names.contains(&s.name)) {
        names.push(s.name.clone());
    }
    names
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use otherdesk_platform::{ClipData, Image, MemoryClipboard};

    pub(crate) fn node(home: &std::path::Path, name: &str) -> Node {
        node_with_clipboard(home, name, None)
    }

    fn node_with_clipboard(home: &std::path::Path, name: &str, clipboard: Option<MemoryClipboard>) -> Node {
        let config = NodeConfig {
            name: name.into(),
            home: home.to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: clipboard.map(|c| Box::new(c) as Box<dyn Clipboard>),
            screens: None,
            desktops: None,
            mounter: None,
            updater: None,
        };
        Node::start(config, |_| {}).unwrap()
    }

    pub(crate) fn addr(n: &Node) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], n.port()))
    }

    pub(crate) fn status_of(n: &Node, other: DeviceId) -> Option<Status> {
        n.snapshot().computers.into_iter().find(|c| c.id == other).map(|c| c.status)
    }

    pub(crate) fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Keeps `n` from dialing `other` by itself, for tests that play `other`
    /// and expect something else to arrive: it is marked as being dialed.
    pub(crate) fn not_redialed(n: &Node, other: DeviceId) {
        let dial = Dial { number: 0, cancelled: Arc::default(), begun: Arc::default() };
        n.0.state().dialing.insert(other, dial);
    }

    fn code_of(n: &Node, other: DeviceId) -> Option<PairingCode> {
        match status_of(n, other)? {
            Status::Pairing { code, .. } => Some(code),
            _ => None,
        }
    }

    #[test]
    fn connected_computers_time_their_connection() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(ha.path(), "desk-a"), node(hb.path(), "desk-b"));
        pair(&a, &b);
        // Timed as soon as they connect, not at the next round of pings.
        wait_for("A to time B", || computer(&a, b.id()).latency.is_some());
        let latency = computer(&a, b.id()).latency.unwrap();
        assert!(latency.round_trip < Duration::from_secs(1), "{latency:?}");
        // On this computer, unless the tests running beside it are slow.
        assert!(computer(&a, b.id()).quality().is_some());
        wait_for("B to time A", || computer(&b, a.id()).latency.is_some());
    }

    pub(crate) fn pair(a: &Node, b: &Node) {
        pair_via(a, b, addr(b));
    }

    /// Pairs `a` with `b`, dialing `b` at `via` (a stand-in for a network).
    pub(crate) fn pair_via(a: &Node, b: &Node, via: SocketAddr) {
        a.pair_address(via);
        wait_for("both sides to start pairing", || code_of(a, b.id()).is_some() && code_of(b, a.id()).is_some());
        assert_eq!(code_of(a, b.id()), code_of(b, a.id()), "both screens show the same code");
        a.confirm(b.id());
        wait_for("the other side to hear of it", || {
            matches!(status_of(b, a.id()), Some(Status::Pairing { confirmed_there: true, .. }))
        });
        // One confirmation is not enough.
        std::thread::sleep(Duration::from_millis(200));
        for (n, other) in [(a, b), (b, a)] {
            assert!(matches!(status_of(n, other.id()), Some(Status::Pairing { .. })));
        }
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

    fn serial_of(n: &Node, other: DeviceId) -> Option<u64> {
        n.0.state().sessions.get(&other).map(|s| s.serial)
    }

    #[test]
    fn reconnects_by_itself_after_the_connection_drops() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        pair(&a, &b);
        let before = serial_of(&a, b.id());

        // The network drops the connection. Nothing here discovers B again
        // (as when discovery lost it with the network): A must still find
        // its way back.
        a.0.state().sessions.get(&b.id()).unwrap().outbox.close();
        wait_for("a new connection", || {
            serial_of(&a, b.id()).is_some_and(|s| Some(s) != before)
                && status_of(&a, b.id()) == Some(Status::Connected)
                && status_of(&b, a.id()) == Some(Status::Connected)
        });
    }

    #[test]
    fn after_a_restart_it_reconnects_where_the_other_was_saved_to_be() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        pair(&a, &b);
        a.shutdown();
        wait_for("B to notice", || status_of(&b, a.id()) == Some(Status::Paired));
        // It listens on another port now, where B doesn't know to dial it.
        let a2 = node(ha.path(), "desk-a");
        assert!(a2.0.state().addrs_of(&b.id()).is_empty(), "nothing but the disk says where B is");
        wait_for("A to reconnect by itself", || {
            status_of(&a2, b.id()) == Some(Status::Connected) && status_of(&b, a2.id()) == Some(Status::Connected)
        });
        assert_eq!(a2.0.state().sessions.get(&b.id()).unwrap().initiator, a2.id());
    }

    #[test]
    fn saved_addresses_that_lead_elsewhere_are_passed_over() {
        let (ha, hb, hc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        let c = node(hc.path(), "desk-c");
        pair(&a, &b);
        a.shutdown();
        wait_for("B to notice", || status_of(&b, a.id()) == Some(Status::Paired));
        // Nothing answers at the latest; C has the one before; then B's.
        let mut saved = PairedStore::load(ha.path()).unwrap();
        saved.set_addrs(&b.id(), vec![NOWHERE, addr(&c), addr(&b)]).unwrap();

        let a2 = node(ha.path(), "desk-a");
        wait_for("A to reach B", || {
            assert_eq!(status_of(&a2, c.id()), None, "A doesn't ask C to pair");
            assert_eq!(status_of(&c, a2.id()), None);
            status_of(&a2, b.id()) == Some(Status::Connected)
        });
        // The one that worked is tried first from now on.
        wait_for("A to save it", || {
            PairedStore::load(ha.path()).unwrap().get(&b.id()).unwrap().addrs == [addr(&b), NOWHERE, addr(&c)]
        });
    }

    #[test]
    fn a_computer_that_took_a_saved_address_is_not_a_problem() {
        let (ha, hc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let c = node(hc.path(), "desk-c");
        let b = DeviceId([7; 32]);
        {
            let mut st = a.0.state();
            st.paired.insert(b, "desk-b".into()).unwrap();
            st.paired.set_addrs(&b, vec![addr(&c)]).unwrap();
        }
        wait_for("A to try it", || problem_with(&a, b).is_some());
        assert_eq!(problem_with(&a, b), Some(Problem::Unreachable));
        assert_eq!(status_of(&a, c.id()), None);
        assert_eq!(status_of(&c, a.id()), None);
    }

    #[test]
    fn saved_addresses_are_tried_now_and_then_after_the_others() {
        let home = tempfile::tempdir().unwrap();
        let a = node(home.path(), "desk-a");
        let b = DeviceId([7; 32]);
        let at = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let mut st = a.0.state();
        st.paired.insert(b, "desk-b".into()).unwrap();
        // Nowhere to dial.
        assert_eq!(st.redial_due(&b, false), None);

        st.paired.set_addrs(&b, vec![at(1), at(2)]).unwrap();
        let tried =
            |near: &[SocketAddr], saved: &[SocketAddr]| Some(Places { near: near.to_vec(), saved: saved.to_vec() });
        assert_eq!(st.redial_due(&b, false), tried(&[], &[at(1), at(2)]));
        // Not again at once; where it was just now, yes, and only once.
        assert_eq!(st.redial_due(&b, false), None);
        st.last_addr.insert(b, at(1));
        assert_eq!(st.redial_due(&b, false), tried(&[at(1)], &[]));
        *st.tried_saved.get_mut(&b).unwrap() -= SAVED_EVERY;
        assert_eq!(st.redial_due(&b, false), tried(&[at(1)], &[at(2)]));

        // Forgotten, there is nowhere left; seen by discovery, neither.
        st.forget(&b).unwrap();
        assert_eq!(st.redial_due(&b, false), None);
        let found =
            FoundComputer { name: "desk-b".into(), addrs: vec![at(3)], fullname: String::new(), protocol: None };
        st.found.insert(b, found);
        assert_eq!(st.redial_due(&b, true), None);
    }

    #[test]
    fn unpairing_ends_the_tries_at_saved_addresses() {
        let home = tempfile::tempdir().unwrap();
        let a = node(home.path(), "desk-a");
        let b = DeviceId([7; 32]);
        // The first keeps A waiting: it answers, and then says nothing.
        let (first, second) = (TcpListener::bind("127.0.0.1:0").unwrap(), TcpListener::bind("127.0.0.1:0").unwrap());
        {
            let mut st = a.0.state();
            st.paired.insert(b, "desk-b".into()).unwrap();
            let addrs = vec![first.local_addr().unwrap(), second.local_addr().unwrap()];
            st.paired.set_addrs(&b, addrs).unwrap();
        }
        let (held, _) = first.accept().unwrap();
        a.unpair(b).unwrap();
        drop(held);
        first.set_nonblocking(true).unwrap();
        second.set_nonblocking(true).unwrap();
        std::thread::sleep(PING_EVERY + SAVED_EVERY);
        assert!(first.accept().is_err() && second.accept().is_err(), "A goes on dialing it");
        assert_eq!(status_of(&a, b), None);
    }

    #[test]
    fn a_paired_computer_dialed_again_stays_paired() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        pair(&a, &b);
        b.shutdown();
        wait_for("A to notice", || status_of(&a, b.id()) == Some(Status::Paired));

        // B's address now answers and then says nothing, like a network
        // that's half back: each dial waits a long while.
        let hole = TcpListener::bind("127.0.0.1:0").unwrap();
        a.0.state().last_addr.insert(b.id(), hole.local_addr().unwrap());
        let start = Instant::now();
        let mut dialed = false;
        while start.elapsed() < PING_EVERY * 2 {
            dialed |= a.0.state().dialing.contains_key(&b.id());
            // Not moved out of the paired computers to "connecting" and back.
            assert_eq!(status_of(&a, b.id()), Some(Status::Paired));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(dialed, "A keeps dialing B");
    }

    #[test]
    fn another_computer_at_the_old_address_is_left_alone() {
        let (ha, hb, hc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        let c = node(hc.path(), "desk-c");
        pair(&a, &b);
        b.shutdown();
        wait_for("A to notice", || status_of(&a, b.id()) == Some(Status::Paired));

        // C has B's address now (the network gave it to C).
        a.0.state().last_addr.insert(b.id(), addr(&c));
        std::thread::sleep(PING_EVERY * 2);
        assert_eq!(status_of(&a, c.id()), None, "A doesn't ask C to pair");
        assert_eq!(status_of(&c, a.id()), None);
        assert_eq!(status_of(&a, b.id()), Some(Status::Paired));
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

    #[test]
    fn copies_reach_paired_computers_only() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));

        // While the code is still on screen, nothing is shared.
        a.pair_address(addr(&b));
        wait_for("pairing request", || code_of(&b, a.id()).is_some());
        clip_a.set(ClipData::Text("not yet".into()));
        std::thread::sleep(CLIPBOARD_POLL * 3);
        assert_eq!(clip_b.get(), None);
        a.confirm(b.id());
        b.confirm(a.id());
        wait_for("both to connect", || {
            status_of(&a, b.id()) == Some(Status::Connected) && status_of(&b, a.id()) == Some(Status::Connected)
        });

        clip_a.set(ClipData::Text("olá do A".into()));
        wait_for("text to reach B", || clip_b.get() == Some(ClipData::Text("olá do A".into())));
        let seen = b.snapshot().clipboard.unwrap();
        assert_eq!((seen.what, seen.from.as_deref()), (Copied::Text { chars: 8 }, Some("desk-a")));

        let img = Image { width: 2, height: 2, rgba: (0..16).collect() };
        clip_b.set(ClipData::Image(img.clone()));
        wait_for("image to reach A", || clip_a.get() == Some(ClipData::Image(img.clone())));
        // And it doesn't bounce back to B as a new copy.
        std::thread::sleep(CLIPBOARD_POLL * 3);
        assert_eq!(b.snapshot().clipboard.unwrap().from, None);
        assert_eq!(a.snapshot().clipboard.unwrap().from.as_deref(), Some("desk-b"));
    }

    /// A paired computer played by the test, message by message.
    fn stand_in(home: &std::path::Path, name: &str) -> (Identity, TcpListener, SocketAddr) {
        let id = Identity::load_or_create(home, name.into()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        (id, listener, at)
    }

    fn says_hello(version: u16, trusted: bool) -> Message {
        Message::Hello { version, name: "desk-b".into(), trusted, port: 1, app: None }
    }

    /// Says hello as a computer that isn't paired, and agrees on the code.
    fn asks_to_pair(ch: &mut secure::Channel, dialed: bool) -> PairingCode {
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        pairing::agree(ch, dialed, || {}).unwrap()
    }

    /// Reads until the last thing said before the connection closed.
    fn last_said(ch: &mut secure::Channel) -> Option<Message> {
        std::iter::from_fn(|| read_message(&mut ch.reader).ok()).last()
    }

    fn sees(n: &Node, id: DeviceId, at: SocketAddr, protocol: u16) {
        let found = Found::Up {
            id,
            name: "desk-b".into(),
            addrs: vec![at],
            fullname: "desk-b._otherdesk._tcp.local.".into(),
            protocol: Some(protocol),
        };
        on_found(&n.0, found);
    }

    fn problem_with(n: &Node, id: DeviceId) -> Option<Problem> {
        n.snapshot().computers.into_iter().find(|c| c.id == id).and_then(|c| c.problem)
    }

    #[test]
    fn unpairing_while_the_other_computer_connects_stays_unpaired() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        a.0.state().paired.insert(b.id, "desk-b".into()).unwrap();

        let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { trusted: true, .. }));
        a.unpair(b.id).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, true)).unwrap();
        // Told, so that it forgets too.
        assert_eq!(last_said(&mut ch), Some(Message::Unpair));
        assert_eq!(status_of(&a, b.id), None);
        assert!(!PairedStore::load(ha.path()).unwrap().contains(&b.id));
    }

    #[test]
    fn unpairing_a_computer_being_dialed_stays_unpaired() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let (b, listener, at) = stand_in(hb.path(), "desk-b");
        a.0.state().paired.insert(b.id, "desk-b".into()).unwrap();
        dial(&a.0, Some(b.id), vec![at]);

        let mut ch = secure::accept(listener.accept().unwrap().0, &b).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { trusted: true, .. }));
        a.unpair(b.id).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, true)).unwrap();
        assert_eq!(last_said(&mut ch), Some(Message::Unpair));
        assert_eq!(status_of(&a, b.id), None);
    }

    #[test]
    fn cancelling_while_it_is_dialed_hangs_up_when_it_answers() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let (b, listener, at) = stand_in(hb.path(), "desk-b");
        sees(&a, b.id, at, PROTOCOL_VERSION);
        a.pair(b.id).unwrap();
        assert_eq!(status_of(&a, b.id), Some(Status::Connecting));

        let mut ch = secure::accept(listener.accept().unwrap().0, &b).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        a.reject(b.id);
        assert_eq!(status_of(&a, b.id), Some(Status::Found));
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
        pairing::agree(&mut ch, false, || {}).unwrap();
        assert_eq!(last_said(&mut ch), Some(Message::PairReject));
        assert_eq!((status_of(&a, b.id), problem_with(&a, b.id)), (Some(Status::Found), None));
    }

    #[test]
    fn there_is_no_code_until_it_is_agreed_on() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let asked: Arc<Mutex<Vec<DeviceId>>> = Arc::default();
        let heard = asked.clone();
        let config = NodeConfig {
            name: "desk-a".into(),
            home: ha.path().to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: None,
            desktops: None,
            mounter: None,
            updater: None,
        };
        let a = Node::start(config, move |e| {
            if let Event::PairingRequested { id, .. } = e {
                lock(&heard).push(id);
            }
        })
        .unwrap();
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        let nothing_shows = || {
            std::thread::sleep(Duration::from_millis(200));
            a.confirm(b.id);
            assert_eq!(status_of(&a, b.id), None);
            assert!(lock(&asked).is_empty());
            assert!(!a.0.state().paired.contains(&b.id));
        };

        // Confirmed instead of agreed on: hung up on.
        let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
        write_message(&mut ch.writer, &Message::PairConfirm).unwrap();
        assert!(matches!(last_said(&mut ch), Some(Message::PairCommit(_))));
        nothing_shows();

        // Step by step.
        let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::PairCommit(_)));
        nothing_shows();
        write_message(&mut ch.writer, &Message::PairNonce([1; 32])).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::PairNonce(_)));
        wait_for("the code", || code_of(&a, b.id).is_some());
        wait_for("it to be asked about", || *lock(&asked) == [b.id]);

        // It isn't drawn again: that ends the connection, long before a
        // quiet one would.
        let start = Instant::now();
        write_message(&mut ch.writer, &Message::PairNonce([2; 32])).unwrap();
        last_said(&mut ch);
        assert!(start.elapsed() < IDLE_TIMEOUT / 2, "{:?}", start.elapsed());
        wait_for("it to end", || status_of(&a, b.id).is_none());
    }

    #[test]
    fn a_computer_whose_code_does_not_check_out_is_not_paired_with() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let (b, listener, at) = stand_in(hb.path(), "desk-b");
        sees(&a, b.id, at, PROTOCOL_VERSION);
        a.pair(b.id).unwrap();
        let mut ch = secure::accept(listener.accept().unwrap().0, &b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        write_message(&mut ch.writer, &Message::PairCommit([1; 32])).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::PairNonce(_)));
        write_message(&mut ch.writer, &Message::PairNonce([1; 32])).unwrap();
        assert_eq!(last_said(&mut ch), None);
        wait_for("why", || matches!(problem_with(&a, b.id), Some(Problem::Failed(_))));
        assert_eq!(status_of(&a, b.id), Some(Status::Found));
    }

    /// New keys don't make up for attempts no one confirmed, and what the
    /// person here does, and computers paired already, aren't held up.
    #[test]
    fn computers_that_keep_asking_to_pair_have_to_wait() {
        let homes: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let (a, c) = (node(homes[0].path(), "desk-a"), node(homes[1].path(), "desk-c"));
        pair(&a, &c);
        let someone = || {
            let home = tempfile::tempdir().unwrap();
            Identity::load_or_create(home.path(), "x".into()).unwrap()
        };
        // Says hello as `who`, and what it hears then.
        let asks = |who: &Identity| {
            let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), who).unwrap();
            write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
            assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
            (read_message(&mut ch.reader).unwrap(), ch)
        };
        let refused = |who: &Identity| {
            let (heard, mut ch) = asks(who);
            assert_eq!(last_said(&mut ch), None);
            wait_for("its place to be free", || a.0.asking.in_use() == 0);
            matches!(heard, Message::PairLater { seconds } if seconds > 0)
        };
        for _ in 0..3 {
            assert!(!has_to_wait(asks(&someone()).0));
            wait_for("its place to be free", || a.0.asking.in_use() == 0);
        }
        // As after many more: the wait is long enough not to end meanwhile.
        for _ in 0..5 {
            a.0.state().pace.begin(Instant::now());
        }
        let last = someone();
        assert!(refused(&last));
        assert_eq!(status_of(&a, last.id), None);
        a.confirm(last.id);
        assert!(!a.0.state().paired.contains(&last.id));

        // Paired: back at once.
        a.0.state().sessions[&c.id()].outbox.close();
        wait_for("the paired computer to be back", || status_of(&c, a.id()) == Some(Status::Connected));

        // Asked for here: it begins, though that computer makes this one wait
        // and has to connect itself. Once.
        let (b, listener, at) = stand_in(homes[2].path(), "desk-b");
        sees(&a, b.id, at, PROTOCOL_VERSION);
        a.pair(b.id).unwrap();
        let mut ch = secure::accept(listener.accept().unwrap().0, &b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        write_message(&mut ch.writer, &Message::PairLater { seconds: 60 }).unwrap();
        assert_eq!(last_said(&mut ch), None);
        wait_for("why", || matches!(problem_with(&a, b.id), Some(Problem::Failed(why)) if why.contains("60 s")));
        assert!(!has_to_wait(asks(&b).0));
        wait_for("its place to be free", || a.0.asking.in_use() == 0);
        assert!(refused(&b));

        // And opened from here, it always begins.
        a.pair(b.id).unwrap();
        let mut ch = secure::accept(listener.accept().unwrap().0, &b).unwrap();
        let code = asks_to_pair(&mut ch, false);
        wait_for("the code", || code_of(&a, b.id) == Some(code));
    }

    /// Whether it was made to wait, rather than begun with.
    fn has_to_wait(heard: Message) -> bool {
        match heard {
            Message::PairLater { .. } => true,
            Message::PairCommit(_) => false,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_dial_is_one_attempt_whatever_other_addresses_there_are() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let (b, first, at_first) = stand_in(hb.path(), "desk-b");
        let second = TcpListener::bind("127.0.0.1:0").unwrap();
        dial(&a.0, Some(b.id), vec![at_first, second.local_addr().unwrap()]);
        let mut ch = secure::accept(first.accept().unwrap().0, &b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        write_message(&mut ch.writer, &Message::PairCommit([1; 32])).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::PairNonce(_)));
        ch.writer.shutdown();
        wait_for("the dial to end", || a.0.state().dialing.is_empty());
        second.set_nonblocking(true).unwrap();
        assert_eq!(second.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);

        // One that ends before that is no attempt: the next address is tried.
        second.set_nonblocking(false).unwrap();
        dial(&a.0, Some(b.id), vec![at_first, second.local_addr().unwrap()]);
        drop(first.accept().unwrap());
        drop(second.accept().unwrap());
    }

    #[test]
    fn saying_it_is_paired_already_does_not_pair_a_computer() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, true)).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { trusted: false, .. }));
        let code = pairing::agree(&mut ch, true, || {}).unwrap();
        wait_for("the code", || code_of(&a, b.id) == Some(code));
        assert!(!a.0.state().paired.contains(&b.id));
    }

    /// What 0.6.2 left in `paired.json` still pairs the two: they connect
    /// with no code.
    #[test]
    fn computers_paired_before_the_code_was_agreed_on_this_way_stay_paired() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        let saved = format!(
            r#"{{ "{}": {{ "name": "desk-b", "addrs": ["127.0.0.1:1"], "macs": [[1, 2, 3, 4, 5, 6]] }} }}"#,
            b.id.to_hex()
        );
        std::fs::write(ha.path().join("paired.json"), saved).unwrap();
        let a = node(ha.path(), "desk-a");
        assert_eq!(status_of(&a, b.id), Some(Status::Paired));
        let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, true)).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { trusted: true, .. }));
        assert_eq!(read_message(&mut ch.reader).unwrap(), Message::Ping);
        assert_eq!(status_of(&a, b.id), Some(Status::Connected));
    }

    #[test]
    fn other_versions_are_told_apart_before_any_code_whoever_dials() {
        for version in [PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
            let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let a = node(ha.path(), "desk-a");
            let (b, listener, at) = stand_in(hb.path(), "desk-b");
            let incompatible = Some(Problem::Incompatible { protocol: version });
            for a_dials in [true, false] {
                // It announced this version, so it is worth a try.
                sees(&a, b.id, at, PROTOCOL_VERSION);
                assert_eq!(problem_with(&a, b.id), None);
                let mut ch = if a_dials {
                    a.pair(b.id).unwrap();
                    secure::accept(listener.accept().unwrap().0, &b).unwrap()
                } else {
                    secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap()
                };
                write_message(&mut ch.writer, &says_hello(version, false)).unwrap();
                // It hears this one's version too, and nothing it may not know.
                let last = last_said(&mut ch);
                assert!(matches!(last, Some(Message::Hello { version: PROTOCOL_VERSION, .. })), "{last:?}");
                wait_for("its version", || problem_with(&a, b.id) == incompatible);
            }
        }
    }

    #[test]
    fn pairing_that_fails_says_why() {
        let (ha, hb, hc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, c) = (node(ha.path(), "desk-a"), node(hc.path(), "desk-c"));
        let (b, listener, at) = stand_in(hb.path(), "desk-b");
        let b_id = b.id;

        // Another computer has its address now.
        sees(&a, b_id, addr(&c), PROTOCOL_VERSION);
        assert_eq!(problem_with(&a, b_id), None);
        a.pair(b_id).unwrap();
        wait_for("a different computer", || problem_with(&a, b_id) == Some(Problem::DifferentComputer));
        assert_eq!(status_of(&a, b_id), Some(Status::Found));

        // It answers, and someone there cancels; or it just goes away.
        for (bye, problem) in [(Some(Message::PairReject), Problem::Declined), (None, Problem::Interrupted)] {
            sees(&a, b_id, at, PROTOCOL_VERSION);
            a.pair(b_id).unwrap();
            assert_eq!(problem_with(&a, b_id), None, "tried again: nothing to say yet");
            let mut ch = secure::accept(listener.accept().unwrap().0, &b).unwrap();
            let code = asks_to_pair(&mut ch, false);
            wait_for("the code", || code_of(&a, b_id) == Some(code));
            if let Some(bye) = bye {
                write_message(&mut ch.writer, &bye).unwrap();
                last_said(&mut ch);
            }
            ch.writer.shutdown();
            wait_for("why it ended", || problem_with(&a, b_id) == Some(problem.clone()));
        }

        // It isn't there.
        drop(listener);
        a.pair(b_id).unwrap();
        wait_for("no answer", || problem_with(&a, b_id) == Some(Problem::Unreachable));

        // Not said for ever.
        a.0.state().problems.get_mut(&b_id).unwrap().1 -= PROBLEM_SHOWN;
        assert_eq!(problem_with(&a, b_id), None);
    }

    #[test]
    fn computers_on_another_version_are_shown_as_incompatible() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let (b, listener, at) = stand_in(hb.path(), "desk-b");
        let newer = PROTOCOL_VERSION + 1;
        let incompatible = Some(Problem::Incompatible { protocol: newer });
        // Seen on the network, never paired.
        sees(&a, b.id, at, newer);
        assert_eq!((status_of(&a, b.id), problem_with(&a, b.id)), (Some(Status::Found), incompatible.clone()));

        // Found out only when it answers.
        sees(&a, b.id, at, PROTOCOL_VERSION);
        assert_eq!(problem_with(&a, b.id), None);
        a.pair(b.id).unwrap();
        let mut ch = secure::accept(listener.accept().unwrap().0, &b).unwrap();
        write_message(&mut ch.writer, &says_hello(newer, false)).unwrap();
        wait_for("its version", || problem_with(&a, b.id) == incompatible);

        // Updated: it announces the version both speak.
        sees(&a, b.id, at, PROTOCOL_VERSION);
        assert_eq!(problem_with(&a, b.id), None);
    }

    /// Makes saving the paired computers of `node`, in `home`, fail until
    /// undone.
    fn block_saving(node: &Node, home: &std::path::Path) -> std::path::PathBuf {
        let blocked = home.join("paired.json.tmp");
        // Saved with the lock held: not while that goes on.
        let _st = node.0.state();
        std::fs::create_dir(&blocked).unwrap();
        blocked
    }

    #[test]
    fn pairing_that_could_not_be_saved_says_so_until_it_is() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(ha.path(), "desk-a"), node(hb.path(), "desk-b"));
        let blocked = block_saving(&a, ha.path());
        pair(&a, &b);
        assert!(matches!(problem_with(&a, b.id()), Some(Problem::NotSaved(_))));
        assert_eq!(problem_with(&b, a.id()), None);
        std::fs::remove_dir(blocked).unwrap();
        wait_for("it to be saved after all", || problem_with(&a, b.id()).is_none());
        assert!(PairedStore::load(ha.path()).unwrap().contains(&b.id()));
        assert_eq!(status_of(&a, b.id()), Some(Status::Connected));
    }

    #[test]
    fn unpairing_that_could_not_be_saved_disconnects_and_says_so() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(ha.path(), "desk-a"), node(hb.path(), "desk-b"));
        pair(&a, &b);
        let blocked = block_saving(&a, ha.path());
        assert!(a.unpair(b.id()).is_err());
        wait_for("both to forget", || status_of(&a, b.id()).is_none() && status_of(&b, a.id()).is_none());
        std::fs::remove_dir(blocked).unwrap();
        wait_for("it to be saved after all", || !PairedStore::load(ha.path()).unwrap().contains(&b.id()));
    }

    #[test]
    fn unpairing_leaves_no_desktop_showing_the_computer() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(ha.path(), "desk-a"), node(hb.path(), "desk-b"));
        pair(&a, &b);
        let other = "ab".repeat(32);
        for (n, peer) in [(&a, b.id()), (&b, a.id())] {
            n.set_settings(Settings {
                desktops: [("{D1}".to_owned(), peer.to_hex()), ("{D2}".to_owned(), other.clone())].into(),
                ..n.settings()
            })
            .unwrap();
        }
        a.unpair(b.id()).unwrap();
        let left: std::collections::BTreeMap<_, _> = [("{D2}".to_owned(), other)].into();
        wait_for("both to untie it", || a.settings().desktops == left && b.settings().desktops == left);
        wait_for("both to save that", || {
            [&ha, &hb].iter().all(|h| Settings::load(h.path()).is_ok_and(|s| s.desktops == left))
        });
    }

    fn read_all(source: &dyn FileSource, index: usize, offset: u64) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        source.open(index, offset)?.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn copied_files_are_fetched_when_pasted() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));
        pair(&a, &b);

        let files = tempfile::tempdir().unwrap();
        let folder = files.path().join("Fotos");
        std::fs::create_dir(&folder).unwrap();
        // Bigger than one encrypted message and one read buffer.
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(folder.join("grande.bin"), &big).unwrap();
        std::fs::write(folder.join("vazio.txt"), b"").unwrap();
        clip_a.set(ClipData::Files(vec![folder]));

        wait_for("files to reach B", || clip_b.get_files().is_some());
        let (list, source) = clip_b.get_files().unwrap();
        let names: Vec<_> = list.iter().map(|f| (f.path.as_str(), f.dir, f.size)).collect();
        assert_eq!(names, [("Fotos", true, 0), ("Fotos/grande.bin", false, 3_000_000), ("Fotos/vazio.txt", false, 0)]);
        let seen = b.snapshot().clipboard.unwrap();
        assert_eq!(seen.what, Copied::Files { files: 2, bytes: 3_000_000 });

        assert!(read_all(&*source, 1, 0).unwrap() == big);
        assert!(read_all(&*source, 1, 2_999_000).unwrap() == big[2_999_000..]);
        assert_eq!(read_all(&*source, 2, 0).unwrap(), b"");
        assert!(read_all(&*source, 99, 0).is_err(), "only offered files");

        // Once unpaired, nothing more can be fetched.
        a.unpair(b.id()).unwrap();
        wait_for("both to forget", || status_of(&a, b.id()).is_none() && status_of(&b, a.id()).is_none());
        assert!(read_all(&*source, 1, 0).is_err());
    }

    #[test]
    fn a_file_on_its_way_stops_when_sharing_ends() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));
        pair(&a, &b);
        a.set_settings(Settings { max_files_bytes: None, ..a.settings() }).unwrap();

        // More than fits on the way there while nobody reads it.
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(24 << 20).unwrap();
        clip_a.set(ClipData::Files(vec![file.path().to_owned()]));
        wait_for("files to reach B", || clip_b.get_files().is_some());
        let (_, source) = clip_b.get_files().unwrap();
        let begin = || {
            let mut coming = source.open(0, 0).unwrap();
            coming.read_exact(&mut [0; 1000]).unwrap();
            coming
        };
        let rest = |mut coming: Box<dyn Read + Send>| std::io::copy(&mut coming, &mut std::io::sink());

        let coming = begin();
        a.set_settings(Settings { share_files: false, ..a.settings() }).unwrap();
        assert!(rest(coming).is_err(), "files were turned off");
        a.set_settings(Settings { share_files: true, ..a.settings() }).unwrap();

        let coming = begin();
        a.unpair(b.id()).unwrap();
        assert!(rest(coming).is_err(), "unpaired");
    }

    #[test]
    fn a_computer_that_is_not_paired_cannot_fetch() {
        let (ha, hb, hc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_c) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node(hb.path(), "desk-b");
        let c = node_with_clipboard(hc.path(), "desk-c", Some(clip_c.clone()));
        pair(&a, &c);

        // A offers a file to C, which it is paired with.
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"secret").unwrap();
        clip_a.set(ClipData::Files(vec![file.path().to_owned()]));
        wait_for("files to reach C", || clip_c.get_files().is_some());
        let offer = a.0.clipboard.as_ref().unwrap().latest_offer().unwrap();

        // B, not paired, asks for it with the right offer number.
        let tcp = TcpStream::connect(addr(&a)).unwrap();
        let mut ch = secure::connect(tcp, &b.0.me).unwrap();
        write_message(&mut ch.writer, &Message::Fetch { offer, index: 0, offset: 0 }).unwrap();
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
        assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::FileError(_)));
    }

    #[test]
    fn each_computer_applies_its_own_file_settings() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));
        pair(&a, &b);
        b.set_settings(Settings { max_files_bytes: Some(1000), ..Settings::default() }).unwrap();

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), [7u8; 5000]).unwrap();
        clip_a.set(ClipData::Files(vec![file.path().to_owned()]));
        wait_for("B to turn it down", || b.snapshot().clipboard.is_some_and(|c| c.refused.is_some()));
        assert!(clip_b.get_files().is_none());
        assert!(b.snapshot().clipboard.unwrap().refused.unwrap().contains("limit"));

        // And the setting is still there after a restart.
        b.shutdown();
        let b2 = node(hb.path(), "desk-b");
        assert_eq!(b2.settings().max_files_bytes, Some(1000));
    }

    #[test]
    fn waking_a_computer_says_how_it_went() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        pair(&a, &b);
        let wake_of = |id: DeviceId| a.snapshot().computers.iter().find(|c| c.id == id).map(|c| c.wake);
        // A made-up adapter: the packets wake no one.
        let macs = vec![[0x02, 0, 0, 0, 0, 0x01]];
        a.0.state().paired.set_macs(&b.id(), macs.clone()).unwrap();
        assert_eq!(wake_of(b.id()), Some(Wake::Ready));

        b.shutdown();
        wait_for("A to notice", || status_of(&a, b.id()) == Some(Status::Paired));
        a.wake(b.id()).unwrap();
        assert_eq!(wake_of(b.id()), Some(Wake::Waking));
        a.0.state().waking.insert(b.id(), Instant::now().checked_sub(WAKING_FOR).unwrap());
        assert_eq!(wake_of(b.id()), Some(Wake::NoAnswer));
        a.wake(b.id()).unwrap();
        assert_eq!(wake_of(b.id()), Some(Wake::Waking));

        // Once it's back, there's nothing more to say.
        let b2 = node(hb.path(), "desk-b");
        b2.pair_address(addr(&a));
        wait_for("B to be back", || status_of(&a, b.id()) == Some(Status::Connected));
        assert!(a.0.state().waking.is_empty());

        // Last seen on a network this computer isn't on: no packet reaches it.
        let elsewhere = DeviceId([0x77; 32]);
        {
            let mut st = a.0.state();
            st.paired.insert(elsewhere, "far-away".into()).unwrap();
            st.paired.remember_addr(&elsewhere, "203.0.113.9:47480".parse().unwrap()).unwrap();
            st.paired.set_macs(&elsewhere, macs).unwrap();
        }
        assert_eq!(wake_of(elsewhere), Some(Wake::Away));
    }

    /// A relay server on this computer, like the one on a VPS, for as long
    /// as it is kept.
    struct Relay {
        url: String,
        _server: Box<dyn std::any::Any>,
        _rt: tokio::runtime::Runtime,
    }

    fn relay() -> Relay {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_, url, server) = rt.block_on(iroh::test_utils::run_relay_server()).unwrap();
        Relay { url: url.to_string(), _server: Box::new(server), _rt: rt }
    }

    fn turn_internet_on(n: &Node, relay: &Relay) {
        n.set_settings(Settings { internet: Some(relay.url.clone()), ..n.settings() }).unwrap();
        wait_for("the relay to take us", || n.snapshot().me.internet == InternetStatus::Online);
    }

    fn knows_how_to_reach(n: &Node, other: DeviceId) -> bool {
        n.0.state().paired.get(&other).is_some_and(|p| p.internet.is_some())
    }

    fn over_internet(n: &Node, other: DeviceId) -> bool {
        n.0.state().sessions.get(&other).is_some_and(|s| s.phase == Phase::Connected && s.route == Route::Internet)
    }

    fn link_of(n: &Node, other: DeviceId) -> Option<Link> {
        n.snapshot().computers.iter().find(|c| c.id == other).and_then(|c| c.link)
    }

    fn connect_over_internet(a: &Node, b: &Node) {
        let start = Instant::now();
        while !(over_internet(a, b.id()) && over_internet(b, a.id())) {
            assert!(start.elapsed() < INTERNET_TIMEOUT * 2, "timed out waiting to connect over the internet");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// An address where nothing answers, as a computer's old one does from
    /// another network.
    const NOWHERE: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 1);

    /// Takes `n` off the local network `other` is on, and drops the
    /// connection to it. Both really are on this computer, where `other`
    /// would still answer: the address `n` keeps for it leads nowhere
    /// instead.
    fn leave_the_network(n: &Node, other: DeviceId) {
        let mut st = n.0.state();
        st.last_addr.clear();
        st.found.clear();
        st.paired.set_addrs(&other, vec![NOWHERE]).unwrap();
        if let Some(session) = st.sessions.get(&other) {
            session.outbox.close();
        }
    }

    #[test]
    fn paired_on_the_network_they_meet_again_over_the_internet() {
        let relay = relay();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));
        turn_internet_on(&a, &relay);
        turn_internet_on(&b, &relay);
        pair(&a, &b);
        wait_for("each to say how to reach it", || knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));

        assert_eq!(link_of(&a, b.id()), Some(Link::Local));
        leave_the_network(&a, b.id());
        leave_the_network(&b, a.id());
        connect_over_internet(&a, &b);
        // Both on this computer: once hole punching finds the direct path,
        // it is the local network's.
        wait_for("the direct path", || {
            link_of(&a, b.id()) == Some(Link::Local) && link_of(&b, a.id()) == Some(Link::Local)
        });

        // The clipboard, and files fetched as they are pasted, go over it.
        clip_a.set(ClipData::Text("por cima da internet".into()));
        wait_for("the copy to reach B", || clip_b.get() == Some(ClipData::Text("por cima da internet".into())));
        let files = tempfile::tempdir().unwrap();
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(files.path().join("grande.bin"), &big).unwrap();
        clip_a.set(ClipData::Files(vec![files.path().join("grande.bin")]));
        wait_for("files to reach B", || clip_b.get_files().is_some());
        let (_, source) = clip_b.get_files().unwrap();
        assert!(read_all(&*source, 0, 0).unwrap() == big);

        // And after a restart it finds its way back the same way.
        a.shutdown();
        wait_for("B to notice", || status_of(&b, a.id()) == Some(Status::Paired));
        let a2 = node(ha.path(), "desk-a");
        assert_eq!(a2.settings().internet.as_deref(), Some(relay.url.as_str()));
        connect_over_internet(&a2, &b);
    }

    #[test]
    fn saved_addresses_do_not_hold_up_the_internet() {
        internet_despite_saved_addresses(true);
    }

    #[test]
    fn saved_addresses_do_not_hold_up_the_internet_once_it_is_back() {
        internet_despite_saved_addresses(false);
    }

    /// Restarts a computer whose saved addresses lead nowhere, and has it
    /// connect over the internet: first dialing with it there (`online`), or
    /// as soon as it runs, when the relay may still be out of reach.
    fn internet_despite_saved_addresses(online: bool) {
        let relay = relay();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        turn_internet_on(&a, &relay);
        turn_internet_on(&b, &relay);
        pair(&a, &b);
        wait_for("each to say how to reach it", || knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));
        part(&a, &b);
        a.shutdown();
        wait_for("B to notice", || !b.0.state().sessions.contains_key(&a.id()));
        // Each answers and then says nothing: worse than not answering.
        let holes: Vec<TcpListener> = (0..4).map(|_| TcpListener::bind("127.0.0.1:0").unwrap()).collect();
        let mut saved = PairedStore::load(ha.path()).unwrap();
        saved.set_addrs(&b.id(), holes.iter().map(|hole| hole.local_addr().unwrap()).collect()).unwrap();
        // Only A dials, so that it is A's order that is seen.
        not_redialed(&b, a.id());

        let a2 = node(ha.path(), "desk-a");
        if online {
            not_redialed(&a2, b.id());
            wait_for("the relay to take A", || a2.snapshot().me.internet == InternetStatus::Online);
            a2.0.state().dialing.remove(&b.id());
        }
        connect_over_internet(&a2, &b);
        for hole in &holes {
            hole.set_nonblocking(true).unwrap();
        }
        assert!(holes[1..].iter().all(|hole| hole.accept().is_err()), "the internet waited for them");
    }

    #[test]
    fn where_nothing_gets_through_they_go_through_the_relay() {
        let relay = relay();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));
        for n in [&a, &b] {
            *lock(&n.0.internet_bind) = Bind::RelayOnly;
            turn_internet_on(n, &relay);
        }
        pair(&a, &b);
        wait_for("each to say how to reach it", || knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));

        leave_the_network(&a, b.id());
        leave_the_network(&b, a.id());
        connect_over_internet(&a, &b);
        wait_for("the relay path", || {
            link_of(&a, b.id()) == Some(Link::Relay) && link_of(&b, a.id()) == Some(Link::Relay)
        });
        clip_a.set(ClipData::Text("pelo relay".into()));
        wait_for("the copy to reach B", || clip_b.get() == Some(ClipData::Text("pelo relay".into())));
    }

    /// As from inside a company: the relay's name means nothing on this
    /// network, and the way out is a proxy that asks for the Windows sign-in.
    #[cfg(windows)]
    #[test]
    fn copies_cross_a_company_proxy() {
        use crate::bridge::testing::{Asks, FakeProxy};
        let mut relay = relay();
        let port = relay.url.trim_end_matches('/').rsplit_once(':').unwrap().1.to_owned();
        relay.url = format!("https://relay.corp.invalid:{port}/");
        let proxy = FakeProxy::start(Asks::Ntlm { closing: false });
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));
        for n in [&a, &b] {
            *lock(&n.0.internet_bind) = Bind::RelayOnly;
            *lock(&n.0.internet_proxies) = proxy.lookup();
            turn_internet_on(n, &relay);
        }
        pair(&a, &b);
        wait_for("each to say how to reach it", || knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));
        leave_the_network(&a, b.id());
        leave_the_network(&b, a.id());
        connect_over_internet(&a, &b);
        clip_a.set(ClipData::Text("pelo proxy".into()));
        wait_for("the copy to reach B", || clip_b.get() == Some(ClipData::Text("pelo proxy".into())));
        clip_b.set(ClipData::Text("e de volta".into()));
        wait_for("the copy to reach A", || clip_a.get() == Some(ClipData::Text("e de volta".into())));
        assert!(proxy.opened.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn a_proxy_that_does_not_allow_the_relay_is_said() {
        use crate::bridge::testing::{Asks, FakeProxy};
        let home = tempfile::tempdir().unwrap();
        let n = node(home.path(), "desk-a");
        *lock(&n.0.internet_bind) = Bind::RelayOnly;
        *lock(&n.0.internet_proxies) = FakeProxy::start(Asks::Forbids).lookup();
        n.set_settings(Settings { internet: Some("https://relay.corp.invalid".into()), ..n.settings() }).unwrap();
        let why = "can't reach relay.corp.invalid (this network's proxy didn't allow it: 403)";
        wait_for("it to say so", || n.snapshot().me.internet == InternetStatus::Unreachable(why.into()));
    }

    /// Takes both off the network they share, for good: neither finds the
    /// other there again.
    fn part(a: &Node, b: &Node) {
        let apart = |n: &Node, other: &Node| {
            let st = n.0.state();
            !st.sessions.contains_key(&other.id())
                && !st.dialing.contains_key(&other.id())
                && st.last_addr.is_empty()
                && st.saved_addrs_of(&other.id()) == [NOWHERE]
        };
        wait_for("both to be apart", || {
            // One may have dialed the other back before that one left too.
            leave_the_network(a, b.id());
            leave_the_network(b, a.id());
            std::thread::sleep(Duration::from_millis(100));
            apart(a, b) && apart(b, a)
        });
    }

    #[test]
    fn turned_on_after_they_part_they_still_meet_over_the_internet() {
        let relay = relay();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));

        // Paired with the internet off, as it is until someone turns it on.
        pair(&a, &b);
        assert_eq!(a.snapshot().me.internet, InternetStatus::Off);
        let reachable = |n: &Node, other: DeviceId| n.snapshot().computers.iter().any(|c| c.id == other && c.internet);
        wait_for("each to say how to reach it", || reachable(&a, b.id()) && reachable(&b, a.id()));

        // Now on different networks: nothing more can be said between them.
        part(&a, &b);
        std::thread::sleep(PING_EVERY * 2);
        assert_eq!(status_of(&a, b.id()), Some(Status::Paired));

        // Turning it on, on each, is all it takes.
        turn_internet_on(&a, &relay);
        turn_internet_on(&b, &relay);
        connect_over_internet(&a, &b);
        clip_a.set(ClipData::Text("ligada depois".into()));
        wait_for("the copy to reach B", || clip_b.get() == Some(ClipData::Text("ligada depois".into())));
        // And each now knows the other's relay, not only its key.
        wait_for("each to say its relay", || {
            let relay_of = |n: &Node, other: DeviceId| {
                n.0.state().paired.get(&other).and_then(|p| p.internet.clone()).and_then(|i| i.relay)
            };
            relay_of(&a, b.id()).is_some() && relay_of(&b, a.id()).is_some()
        });
    }

    #[test]
    fn a_relay_that_moved_since_they_met_is_found_at_ours() {
        let (old, new) = (relay(), relay());
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        turn_internet_on(&a, &old);
        turn_internet_on(&b, &old);
        pair(&a, &b);
        wait_for("each to say how to reach it", || knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));

        // Apart, both are moved to another relay: each still has the other's
        // old one written down.
        part(&a, &b);
        drop(old);
        turn_internet_on(&a, &new);
        turn_internet_on(&b, &new);
        connect_over_internet(&a, &b);
    }

    /// Makes `n` forget how to reach `other` over the internet, as if they
    /// had last connected on an Otherdesk that didn't say.
    fn forget_how_to_reach(n: &Node, other: DeviceId) {
        n.0.state().paired.set_internet(&other, None).unwrap();
    }

    /// The paired computers `n` waits for at a meeting point.
    fn waiting(n: &Node) -> Vec<DeviceId> {
        n.0.internet().map(|i| i.waiting()).unwrap_or_default()
    }

    #[test]
    fn computers_that_never_said_find_each_other_at_their_meeting_point() {
        let relay = relay();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));

        // Paired on an Otherdesk that didn't say how to reach it, and on
        // different networks since.
        pair(&a, &b);
        wait_for("each to say how to reach it", || knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));
        part(&a, &b);
        forget_how_to_reach(&a, b.id());
        forget_how_to_reach(&b, a.id());

        // The internet turned on, on each, is all it takes: no local network.
        turn_internet_on(&a, &relay);
        turn_internet_on(&b, &relay);
        connect_over_internet(&a, &b);
        assert!(knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));
        clip_a.set(ClipData::Text("sem se ver antes".into()));
        wait_for("the copy to reach B", || clip_b.get() == Some(ClipData::Text("sem se ver antes".into())));
        // Neither waits for the other any longer.
        wait_for("both to leave their meeting points", || waiting(&a).is_empty() && waiting(&b).is_empty());
    }

    #[test]
    fn one_that_forgot_the_other_is_told_at_their_meeting_point() {
        let relay = relay();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        pair(&a, &b);
        wait_for("each to say how to reach it", || knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));
        part(&a, &b);
        // Only B forgot: A dials where B said, and is turned away there.
        forget_how_to_reach(&b, a.id());

        turn_internet_on(&a, &relay);
        turn_internet_on(&b, &relay);
        // A doesn't wait for B (it knows where B is), so it is A that goes
        // to where B waits.
        assert!(waiting(&a).is_empty());
        connect_over_internet(&a, &b);
        assert!(knows_how_to_reach(&b, a.id()));
    }

    #[test]
    fn a_stranger_at_a_meeting_point_is_told_nothing() {
        use crate::internet::{greeting, meeting_key, meeting_proof, secret_key};

        let relay = relay();
        let (ha, hb, hc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let c = node(hc.path(), "desk-c");
        // B is paired with A, away, and never said how to reach it.
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        a.0.state().paired.insert(b.id, "desk-b".into()).unwrap();
        turn_internet_on(&a, &relay);
        turn_internet_on(&c, &relay);
        wait_for("A to wait for B", || waiting(&a) == [b.id]);

        // C found out where A waits for B (the relay sees that key) and got
        // hold of what B would show there. It comes with a key of its own.
        let shared = b.shared_secret(&a.id()).unwrap();
        let at = meeting_key(&shared, &a.id(), &b.id).public();
        let stolen = meeting_proof(&shared, &a.id(), &b.id, &secret_key(&b).public(), &at);
        let stranger = c.0.internet().unwrap();
        assert!(stranger.meet_at(at, &greeting(&stolen, None)).is_err());
        assert!(stranger.meet_at(at, &greeting(&[0; 32], None)).is_err());
        assert!(stranger.meet_at(at, b"too short").is_err());
        assert!(!knows_how_to_reach(&a, b.id));

        // B itself is answered, and they connect.
        let b = node(hb.path(), "desk-b");
        b.0.state().paired.insert(a.id(), "desk-a".into()).unwrap();
        turn_internet_on(&b, &relay);
        connect_over_internet(&a, &b);
    }

    #[test]
    fn the_relay_taking_this_computer_is_told() {
        let relay = relay();
        let home = tempfile::tempdir().unwrap();
        Settings { internet: Some(relay.url.clone()), ..Settings::default() }.save(home.path()).unwrap();
        // On from the start: nothing else changes here afterwards.
        let slot: Arc<std::sync::OnceLock<Node>> = Arc::default();
        let seen_online = Arc::new(AtomicBool::new(false));
        let (told, seen) = (slot.clone(), seen_online.clone());
        let config = NodeConfig {
            name: "desk-a".into(),
            home: home.path().to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: None,
            desktops: None,
            mounter: None,
            updater: None,
        };
        let a = Node::start(config, move |_| {
            if let Some(node) = told.get()
                && node.snapshot().me.internet == InternetStatus::Online
            {
                seen.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();
        let _ = slot.set(a.clone());
        // Looked at only when told something changed, as the window does.
        wait_for("word that the relay took us", || seen_online.load(Ordering::SeqCst));
        a.shutdown();
    }

    #[test]
    fn a_relay_that_cannot_be_reached_says_so() {
        let home = tempfile::tempdir().unwrap();
        let a = node(home.path(), "desk-a");
        // Nothing listens there.
        let nowhere = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        a.set_settings(Settings { internet: Some(format!("http://{nowhere}")), ..a.settings() }).unwrap();
        assert_eq!(a.snapshot().me.internet, InternetStatus::Connecting);
        wait_for(
            "it to say the relay can't be reached",
            || matches!(a.snapshot().me.internet, InternetStatus::Unreachable(why) if why.contains("can't reach 127.0.0.1")),
        );
    }

    #[test]
    fn links_say_how_far_the_other_computer_is() {
        let ours: Vec<IpAddr> = ["192.168.100.10", "2804:14c:5b91:8a10::20"].map(|ip| ip.parse().unwrap()).into();
        let direct = |ip: &str| Link::of(Path::Direct(ip.parse().unwrap()), &ours);
        assert_eq!(Link::of(Path::Relay, &ours), Link::Relay);
        assert_eq!(direct("192.168.100.20"), Link::Local);
        assert_eq!(direct("10.0.0.7"), Link::Local);
        assert_eq!(direct("169.254.3.4"), Link::Local);
        assert_eq!(direct("fe80::1"), Link::Local);
        assert_eq!(direct("fd12:3456::1"), Link::Local);
        assert_eq!(direct("168.181.48.184"), Link::Ipv4);
        // Carrier-grade NAT's shared addresses aren't a local network.
        assert_eq!(direct("100.64.1.2"), Link::Ipv4);
        assert_eq!(direct("::ffff:168.181.48.184"), Link::Ipv4);
        assert_eq!(direct("2804:14c::1"), Link::Ipv6);
        // A public IPv6 address on this computer's own network: next door.
        assert_eq!(direct("2804:14c:5b91:8a10:1c2d:3e4f:5a6b:7c8d"), Link::Local);
        assert_eq!(direct("2804:14c:5b91:8a11::20"), Link::Ipv6);
        assert!(!Link::Local.over_internet() && Link::Relay.over_internet());
    }

    #[test]
    fn back_on_the_same_network_they_leave_the_internet_for_it() {
        let relay = relay();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (clip_a, clip_b) = (MemoryClipboard::new(), MemoryClipboard::new());
        let a = node_with_clipboard(ha.path(), "desk-a", Some(clip_a.clone()));
        let b = node_with_clipboard(hb.path(), "desk-b", Some(clip_b.clone()));
        for n in [&a, &b] {
            // Over the internet through the relay only, as from two houses.
            *lock(&n.0.internet_bind) = Bind::RelayOnly;
            turn_internet_on(n, &relay);
        }
        pair(&a, &b);
        wait_for("each to say how to reach it", || knows_how_to_reach(&a, b.id()) && knows_how_to_reach(&b, a.id()));
        part(&a, &b);
        connect_over_internet(&a, &b);

        // B comes home: discovery sees it on A's network.
        let found = Found::Up {
            id: b.id(),
            name: "desk-b".into(),
            addrs: vec![addr(&b)],
            fullname: "desk-b._otherdesk._tcp.local.".into(),
            protocol: Some(PROTOCOL_VERSION),
        };
        on_found(&a.0, found);
        let on_the_lan = |n: &Node, other: DeviceId| {
            n.0.state().sessions.get(&other).is_some_and(|s| matches!(s.route, Route::Lan(_)))
        };
        wait_for("both to move to the local network", || on_the_lan(&a, b.id()) && on_the_lan(&b, a.id()));
        assert_eq!((link_of(&a, b.id()), link_of(&b, a.id())), (Some(Link::Local), Some(Link::Local)));
        // And it stays there: the connection over the internet is gone, on
        // both, and nothing goes back to it.
        std::thread::sleep(PING_EVERY + LAN_EVERY);
        assert!(on_the_lan(&a, b.id()) && on_the_lan(&b, a.id()));
        assert_eq!(status_of(&a, b.id()), Some(Status::Connected));
        clip_a.set(ClipData::Text("de volta em casa".into()));
        wait_for("the copy to reach B", || clip_b.get() == Some(ClipData::Text("de volta em casa".into())));
    }

    #[test]
    fn a_computer_connected_over_the_internet_is_tried_on_the_network_now_and_then() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(ha.path(), "desk-a"), node(hb.path(), "desk-b"));
        pair(&a, &b);
        wait_for("A to keep where B listens", || a.0.state().last_addr.contains_key(&b.id()));
        let mut st = a.0.state();
        // On the local network already: nothing to try.
        assert_eq!(st.lan_due(&b.id()), None);
        st.sessions.get_mut(&b.id()).unwrap().route = Route::Internet;
        let there = st.lan_due(&b.id()).expect("tried where it listened");
        assert_eq!(there, vec![addr(&b)]);
        // Not again at once, there; somewhere new, yes.
        assert_eq!(st.lan_due(&b.id()), None);
        let elsewhere: SocketAddr = "192.168.100.31:47480".parse().unwrap();
        let found =
            FoundComputer { name: "desk-b".into(), addrs: vec![elsewhere], fullname: String::new(), protocol: None };
        st.found.insert(b.id(), found);
        assert_eq!(st.lan_due(&b.id()), Some(vec![elsewhere, addr(&b)]));
        st.tried_lan.get_mut(&b.id()).unwrap().0 -= LAN_EVERY;
        assert!(st.lan_due(&b.id()).is_some());
        // As after a restart, unseen by discovery: where it is saved to have
        // listened.
        st.found.clear();
        st.last_addr.clear();
        assert_eq!(st.lan_due(&b.id()), Some(vec![addr(&b)]));
        // Nowhere on this network: nothing to try.
        st.paired.set_addrs(&b.id(), Vec::new()).unwrap();
        assert_eq!(st.lan_due(&b.id()), None);
        // Put back, so that the connection ends as it should.
        st.sessions.get_mut(&b.id()).unwrap().route = Route::Lan(addr(&b));
    }

    #[test]
    fn computers_not_paired_are_turned_away_on_the_internet() {
        let relay = relay();
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = node(hb.path(), "desk-b");
        turn_internet_on(&a, &relay);
        turn_internet_on(&b, &relay);

        // B knows how to reach A, but A never paired with B.
        let to_a = a.0.internet_addr();
        {
            let mut st = b.0.state();
            st.paired.insert(a.id(), "desk-a".into()).unwrap();
            st.paired.set_internet(&a.id(), Some(to_a)).unwrap();
        }
        let tried = b.0.open(a.id(), Route::Internet, Target::Main, INTERNET_TIMEOUT);
        if let Ok(tcp) = tried {
            // The stream is closed before anything is read from it.
            assert!(secure::connect(tcp, &b.0.me).is_err());
        }
        assert_eq!(status_of(&a, b.id()), None);
    }

    fn node_that_updates(home: &std::path::Path, name: &str, reply: UpdateReply) -> (Node, Arc<Mutex<Vec<String>>>) {
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let heard = asked.clone();
        let config = NodeConfig {
            name: name.into(),
            home: home.to_owned(),
            port: Some(0),
            discovery: false,
            local_only: true,
            clipboard: None,
            screens: None,
            desktops: None,
            mounter: None,
            updater: Some(Arc::new(move |who: &str| {
                lock(&heard).push(who.to_owned());
                reply.clone()
            })),
        };
        (Node::start(config, |_| {}).unwrap(), asked)
    }

    fn computer(n: &Node, other: DeviceId) -> Computer {
        n.snapshot().computers.into_iter().find(|c| c.id == other).unwrap()
    }

    #[test]
    fn a_paired_computer_can_be_asked_to_update() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let started = UpdateReply::Started { from: "0.1.0".into(), to: "0.2.0".into() };
        let (b, asked) = node_that_updates(hb.path(), "desk-b", started.clone());
        pair(&a, &b);
        // Each knows which Otherdesk the other runs.
        let version = PeerVersion { protocol: PROTOCOL_VERSION, app: Some(crate::VERSION.into()) };
        assert_eq!(computer(&a, b.id()).version, Some(version.clone()));
        assert_eq!(computer(&b, a.id()).version, Some(version));

        assert_eq!(a.update_remote(b.id()).unwrap(), started);
        assert_eq!(*lock(&asked), ["desk-a"]);
        assert_eq!(computer(&a, b.id()).update, RemoteUpdate::Answered(started));

        // A computer without an updater says so.
        assert!(matches!(b.update_remote(a.id()).unwrap(), UpdateReply::Refused(_)));
        // Only paired computers can be asked.
        assert!(matches!(a.update_remote(DeviceId([7; 32])), Err(Error::NotFound)));
    }

    #[test]
    fn a_computer_that_forgot_this_one_refuses_to_update() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let (b, asked) = node_that_updates(hb.path(), "desk-b", UpdateReply::UpToDate { version: "0.2.0".into() });
        {
            let mut st = a.0.state();
            st.paired.insert(b.id(), "desk-b".into()).unwrap();
            st.paired.remember_addr(&b.id(), addr(&b)).unwrap();
        }
        not_redialed(&a, b.id());
        assert!(matches!(a.update_remote(b.id()).unwrap(), UpdateReply::Refused(_)));
        assert!(lock(&asked).is_empty());
    }

    /// The point of it all: a computer on another protocol, which can't
    /// connect, still answers.
    #[test]
    fn a_computer_on_another_version_can_still_be_asked_to_update() {
        for theirs in [PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
            let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let a = node(ha.path(), "desk-a");
            let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
            let b_id = b.id;
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let b_addr = listener.local_addr().unwrap();
            {
                let mut st = a.0.state();
                st.paired.insert(b_id, "desk-b".into()).unwrap();
                st.paired.remember_addr(&b_id, b_addr).unwrap();
            }
            not_redialed(&a, b_id);
            let other_version = std::thread::spawn(move || {
                let (tcp, _) = listener.accept().unwrap();
                let mut ch = secure::accept(tcp, &b).unwrap();
                let hello = Message::Hello {
                    version: theirs,
                    name: "desk-b".into(),
                    trusted: true,
                    port: 1,
                    app: Some("9.0.0".into()),
                };
                write_message(&mut ch.writer, &hello).unwrap();
                assert_eq!(read_message(&mut ch.reader).unwrap(), Message::Update);
                let reply = UpdateReply::UpToDate { version: "9.0.0".into() };
                write_message(&mut ch.writer, &Message::Updating(reply)).unwrap();
            });
            let reply = a.update_remote(b_id).unwrap();
            other_version.join().unwrap();
            assert_eq!(reply, UpdateReply::UpToDate { version: "9.0.0".into() });
            let b = computer(&a, b_id);
            let version = b.version.unwrap();
            assert_eq!(
                (version.protocol, version.app.as_deref(), version.compatible()),
                (theirs, Some("9.0.0"), false)
            );
            assert_eq!(b.update, RemoteUpdate::Answered(reply));
        }
    }

    #[test]
    fn an_otherdesk_older_than_updates_says_so() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        let b_id = b.id;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        {
            let mut st = a.0.state();
            st.paired.insert(b_id, "desk-b".into()).unwrap();
            st.paired.remember_addr(&b_id, listener.local_addr().unwrap()).unwrap();
        }
        not_redialed(&a, b_id);
        // An old one says hello, can't read `Update` and hangs up.
        let old = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut ch = secure::accept(tcp, &b).unwrap();
            let hello = Message::Hello { version: 14, name: "desk-b".into(), trusted: true, port: 1, app: None };
            write_message(&mut ch.writer, &hello).unwrap();
            let _ = read_message(&mut ch.reader);
        });
        assert!(matches!(a.update_remote(b_id), Err(Error::TooOldToUpdate)));
        old.join().unwrap();
        assert_eq!(computer(&a, b_id).version, Some(PeerVersion { protocol: 14, app: None }));
    }

    #[test]
    fn coming_back_on_the_new_version_ends_the_update() {
        let home = tempfile::tempdir().unwrap();
        let a = node(home.path(), "desk-a");
        let b = DeviceId([9; 32]);
        let started = UpdateReply::Started { from: "0.1.0".into(), to: "0.2.0".into() };
        let update_of = |n: &Node| n.0.state().updates.get(&b).map(|(u, _)| u.clone());
        a.0.state().updates.insert(b, (RemoteUpdate::Answered(started.clone()), Instant::now()));
        record_version(&a.0, b, 14, Some("0.1.0".into()));
        assert_eq!(update_of(&a), Some(RemoteUpdate::Answered(started)));
        record_version(&a.0, b, PROTOCOL_VERSION, Some("0.2.0".into()));
        assert_eq!(update_of(&a), None);
        // Said not to have made it, and it did after all.
        let refused = RemoteUpdate::Answered(UpdateReply::Refused("too slow".into()));
        a.0.state().updates.insert(b, (refused.clone(), Instant::now()));
        record_version(&a.0, b, PROTOCOL_VERSION, Some("0.2.0".into()));
        assert_eq!(update_of(&a), Some(refused));
        record_version(&a.0, b, PROTOCOL_VERSION, Some("0.3.0".into()));
        assert_eq!(update_of(&a), None);
    }

    #[test]
    fn an_update_that_never_finishes_is_given_up_on() {
        let home = tempfile::tempdir().unwrap();
        let a = node(home.path(), "desk-a");
        let b = DeviceId([9; 32]);
        let started = RemoteUpdate::Answered(UpdateReply::Started { from: "0.1.0".into(), to: "0.2.0".into() });
        let now = Instant::now();
        let mut st = a.0.state();
        st.updates.insert(b, (started.clone(), now));
        assert!(!st.expire_updates(now + UPDATING_FOR - Duration::from_secs(1)));
        assert_eq!(st.updates[&b].0, started);
        assert!(st.expire_updates(now + UPDATING_FOR));
        assert!(
            matches!(&st.updates[&b].0, RemoteUpdate::Answered(UpdateReply::Refused(why)) if why.contains("0.2.0"))
        );
        assert!(!st.expire_updates(now + UPDATING_FOR * 2), "said once");
    }

    #[test]
    fn reconnecting_on_the_old_version_ends_the_update_and_old_failures() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(ha.path(), "desk-a"), node(hb.path(), "desk-b"));
        pair(&a, &b);
        let reconnect = || {
            if let Some(session) = a.0.state().sessions.get(&b.id()) {
                session.outbox.close();
            }
        };
        let started = UpdateReply::Started { from: crate::VERSION.into(), to: "99.0.0".into() };
        a.0.state().updates.insert(b.id(), (RemoteUpdate::Answered(started.clone()), Instant::now()));
        reconnect();
        let still_old = |u: &RemoteUpdate| matches!(u, RemoteUpdate::Answered(UpdateReply::Refused(why)) if why.contains(crate::VERSION));
        wait_for("it to be back", || still_old(&computer(&a, b.id()).update));

        let long_ago = Instant::now() - FAILURE_SHOWN;
        a.0.state().updates.insert(b.id(), (RemoteUpdate::Failed("no answer".into()), long_ago));
        reconnect();
        wait_for("the failure to go", || computer(&a, b.id()).update == RemoteUpdate::Idle);

        // Without connections, step by step.
        let (id, now) = (DeviceId([9; 32]), Instant::now());
        let mut st = a.0.state();
        st.updates.insert(id, (RemoteUpdate::Answered(started.clone()), now));
        st.back_from_update(&id, false, now);
        assert_eq!(st.updates[&id].0, RemoteUpdate::Answered(started), "it never went away");
        st.back_from_update(&id, true, now);
        assert!(still_old(&st.updates[&id].0));
        st.back_from_update(&id, true, now + FAILURE_SHOWN / 2);
        assert!(still_old(&st.updates[&id].0), "the other computer's dial, right after");
        st.back_from_update(&id, false, now + FAILURE_SHOWN);
        assert!(!st.updates.contains_key(&id));
    }

    /// `b`, paired with `a` and connected, that reads nothing more, with a
    /// copy too big for the network to hold on its way to it.
    fn stops_reading(a: &Node, b: &Identity) -> secure::Channel {
        a.0.state().paired.insert(b.id, "desk-b".into()).unwrap();
        let mut ch = secure::connect(TcpStream::connect(addr(a)).unwrap(), b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, true)).unwrap();
        wait_for("it to connect", || status_of(a, b.id) == Some(Status::Connected));
        a.0.state().sessions[&b.id].outbox.send_copy(Arc::new(vec![0; 64 << 20]));
        std::thread::sleep(Duration::from_millis(200));
        ch
    }

    #[test]
    fn a_computer_that_stops_reading_holds_nothing_up() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        let _stuck = stops_reading(&a, &b);
        // Waiting for a write to it would take all of `HANDSHAKE_TIMEOUT`.
        let start = Instant::now();
        a.set_settings(Settings { share_drives: true, ..a.settings() }).unwrap();
        // It connects again: the connection it has is replaced.
        let mut again = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
        write_message(&mut again.writer, &says_hello(PROTOCOL_VERSION, true)).unwrap();
        let before = serial_of(&a, b.id);
        wait_for("the new connection", || serial_of(&a, b.id) != before && serial_of(&a, b.id).is_some());
        a.snapshot();
        assert!(start.elapsed() < HANDSHAKE_TIMEOUT / 2, "{:?}", start.elapsed());

        let _stuck = stops_reading(&a, &b);
        let start = Instant::now();
        a.unpair(b.id).unwrap();
        assert_eq!(status_of(&a, b.id), None);
        assert!(start.elapsed() < HANDSHAKE_TIMEOUT / 2, "{:?}", start.elapsed());
    }

    /// What it says meanwhile is that of a stranger already, and may be too
    /// much of one: it hears all the same that it was unpaired.
    #[test]
    fn an_unpaired_computer_still_sending_hears_that_it_was() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        a.0.state().paired.insert(b.id, "desk-b".into()).unwrap();
        let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
        write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, true)).unwrap();
        wait_for("it to connect", || status_of(&a, b.id) == Some(Status::Connected));
        let copy = |letters| Message::Clipboard(otherdesk_proto::ClipboardContent::Text("x".repeat(letters)));
        a.0.state().sessions[&b.id].outbox.send_copy(Arc::new(encode_frame(&copy(16 << 20)).unwrap()));
        std::thread::sleep(Duration::from_millis(200));
        a.unpair(b.id).unwrap();
        write_message(&mut ch.writer, &copy(2 * MAX_STRANGER_FRAME_BYTES)).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(last_said(&mut ch), Some(Message::Unpair));
    }

    /// Both dial at once, and the other one's connection is there first: the
    /// dial from here is still under way, and still can be called off.
    #[test]
    fn a_dial_still_under_way_is_called_off_when_the_other_computer_connected_first() {
        for paired in [false, true] {
            let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let a = node(ha.path(), "desk-a");
            let (b, listener, at) = stand_in(hb.path(), "desk-b");
            if paired {
                a.0.state().paired.insert(b.id, "desk-b".into()).unwrap();
            }
            dial(&a.0, Some(b.id), vec![at]);
            let (dialed, _) = listener.accept().unwrap();

            let mut first = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
            if paired {
                write_message(&mut first.writer, &says_hello(PROTOCOL_VERSION, true)).unwrap();
            } else {
                asks_to_pair(&mut first, true);
            }
            wait_for("the first connection", || a.0.state().sessions.contains_key(&b.id));
            if paired {
                a.unpair(b.id).unwrap();
            } else {
                a.reject(b.id);
            }
            assert!(last_said(&mut first).is_some());

            let mut ch = secure::accept(dialed, &b).unwrap();
            ch.reader.tcp().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            asks_to_pair(&mut ch, false);
            assert_eq!(last_said(&mut ch), Some(Message::PairReject), "paired: {paired}");
            assert!(!a.0.state().sessions.contains_key(&b.id));
        }
    }

    #[test]
    fn a_stranger_can_only_send_little() {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = node(ha.path(), "desk-a");
        let b = Identity::load_or_create(hb.path(), "desk-b".into()).unwrap();
        let closed = |ch: &mut secure::Channel| {
            ch.reader.tcp().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            last_said(ch);
            let end = read_message(&mut ch.reader).unwrap_err();
            matches!(&end, otherdesk_proto::ProtoError::Io(e) if e.kind() != io::ErrorKind::WouldBlock && e.kind() != io::ErrorKind::TimedOut)
        };
        // Says a big message is coming, first thing, and while it waits to
        // be paired with: hung up on without waiting for it.
        for pairing in [false, true] {
            let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &b).unwrap();
            if pairing {
                let code = asks_to_pair(&mut ch, true);
                wait_for("the code", || code_of(&a, b.id) == Some(code));
            }
            let len = u32::try_from(MAX_STRANGER_FRAME_BYTES + 1).unwrap();
            ch.writer.write_all(&len.to_be_bytes()).unwrap();
            ch.writer.flush().unwrap();
            assert!(closed(&mut ch), "pairing: {pairing}");
        }
    }

    #[test]
    fn strangers_take_only_so_many_places_and_only_for_so_long() {
        let home = tempfile::tempdir().unwrap();
        let a = node(home.path(), "desk-a");
        let mut silent: Vec<_> = (0..MOST_ARRIVING.0).map(|_| TcpStream::connect(addr(&a)).unwrap()).collect();
        wait_for("all places to be taken", || a.0.arriving.in_use() == MOST_ARRIVING.0);
        // One more is hung up on at once.
        let mut more = TcpStream::connect(addr(&a)).unwrap();
        more.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let end = more.read(&mut [0; 1]);
        assert!(!matches!(&end, Err(e) if e.kind() == io::ErrorKind::TimedOut), "{end:?}");
        assert_eq!(a.0.arriving.in_use(), MOST_ARRIVING.0);
        // Those that say nothing, or say it a byte at a time, lose theirs.
        let start = Instant::now();
        while a.0.arriving.in_use() > 0 {
            let _ = silent[0].write_all(&[0]);
            assert!(start.elapsed() < SETUP_TIMEOUT * 2, "{} left", a.0.arriving.in_use());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn only_so_many_computers_wait_to_be_paired_with() {
        let (home, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (node(home.path(), "desk-a"), node(hb.path(), "desk-b"));
        pair(&a, &b);
        let someone = || {
            let home = tempfile::tempdir().unwrap();
            Identity::load_or_create(home.path(), "x".into()).unwrap()
        };
        let asks = |id: Identity| {
            let mut ch = secure::connect(TcpStream::connect(addr(&a)).unwrap(), &id).unwrap();
            write_message(&mut ch.writer, &says_hello(PROTOCOL_VERSION, false)).unwrap();
            assert!(matches!(read_message(&mut ch.reader).unwrap(), Message::Hello { .. }));
            // Not about how often they may ask.
            a.0.state().pace = Pace::default();
            ch
        };
        let mut waiting: Vec<_> = (0..MOST_ASKING.0)
            .map(|_| {
                let mut ch = asks(someone());
                pairing::agree(&mut ch, true, || {}).unwrap();
                ch
            })
            .collect();
        wait_for("all of them to wait", || a.0.asking.in_use() == MOST_ASKING.0 && a.0.arriving.in_use() == 0);
        // Those paired already took none of the places, and still connect.
        assert_eq!(status_of(&a, b.id()), Some(Status::Connected));
        assert!(matches!(last_said(&mut asks(someone())), Some(Message::PairLater { .. })), "not asked about");
        // Unless the person here asked for that one: it needs no place.
        let wanted = someone();
        a.0.state().wanted.insert(wanted.id, Instant::now());
        let mut wanted = asks(wanted);
        assert!(matches!(read_message(&mut wanted.reader).unwrap(), Message::PairCommit(_)));
        waiting.pop().unwrap().writer.shutdown();
        wait_for("its place to be free", || a.0.asking.in_use() == MOST_ASKING.0 - 1);
    }

    #[test]
    fn versions_of_passing_computers_are_not_kept_for_ever() {
        let home = tempfile::tempdir().unwrap();
        let a = node(home.path(), "desk-a");
        let id = |n: usize| {
            let mut id = [1; 32];
            id[..8].copy_from_slice(&n.to_le_bytes());
            DeviceId(id)
        };
        a.0.state().paired.insert(id(0), "desk-b".into()).unwrap();
        for n in 0..MOST_VERSIONS * 2 {
            record_version(&a.0, id(n), 1, Some("9".repeat(10_000)));
        }
        let st = a.0.state();
        assert_eq!(st.versions.len(), MOST_VERSIONS);
        assert!(st.versions.contains_key(&id(0)), "the paired one's is");
        assert_eq!(st.versions[&id(0)].app.as_ref().unwrap().len(), MOST_LETTERS);
    }

    #[test]
    fn a_bad_relay_address_says_why() {
        let home = tempfile::tempdir().unwrap();
        let a = node(home.path(), "desk-a");
        a.set_settings(Settings { internet: Some("not a url".into()), ..a.settings() }).unwrap();
        assert!(matches!(a.snapshot().me.internet, InternetStatus::Failed(_)));
        a.set_settings(Settings { internet: None, ..a.settings() }).unwrap();
        assert_eq!(a.snapshot().me.internet, InternetStatus::Off);
    }
}
