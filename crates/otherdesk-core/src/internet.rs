//! Reaching paired computers over the internet, with iroh: QUIC connections
//! dialed by public key, made directly through NATs where they can be (hole
//! punching) and through a relay server where they can't (carrier-grade NAT
//! on both sides, say).
//!
//! iroh is only the road. Each connection Otherdesk makes on the local
//! network (the main one, file fetches, drives, the screen) becomes a QUIC
//! stream instead, carrying exactly the bytes the TCP connection would:
//! Otherdesk's own Noise handshake still runs inside it, end to end, so the
//! relay sees only encrypted bytes and pairing means what it always meant.
//! The rest of Otherdesk keeps talking to a `TcpStream`: each stream is
//! handed over as one end of a connection on 127.0.0.1, whose other end this
//! module joins to the QUIC stream.
//!
//! Paired computers tell each other their iroh key (derived from the device
//! key, so there is nothing more to keep) and relay each time they connect,
//! whether or not the internet is on yet: turning it on later, with the
//! computers already apart, is enough. Afterwards they find each other
//! through that relay wherever they are. Connections from iroh keys that
//! aren't a paired computer's are closed before any stream is read.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr, Watcher};
use n0_future::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::identity::{DeviceId, Identity};

/// The protocol name both ends of an iroh connection must agree on.
const ALPN: &[u8] = b"otherdesk/1";
/// Keeps connections (and NAT mappings) alive while idle, and notices a
/// computer that went away.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long closing the endpoint may take when Otherdesk stops.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the relay may take to answer before it is said not to: a
/// wrong address or a server that is down never answers at all.
const RELAY_GRACE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });
/// Settings value for number 0's public test servers (relays and lookup).
pub const N0_SERVERS: &str = "n0";

/// Which of a computer's listeners a stream is for: the first byte of
/// every stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Target {
    /// Otherdesk itself: the main connection, file fetches, drives.
    Main = 0,
    /// The screen host (the Windows service on the computer's console).
    Screen = 1,
}

/// The way a connection's data goes right now. iroh starts through the
/// relay and moves to a direct path once hole punching finds one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Path {
    /// Through the relay server.
    Relay,
    /// Straight to the other computer, at this address.
    Direct(IpAddr),
}

/// Which bindings an endpoint gets: tests keep to this computer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Bind {
    /// Every interface, IPv4 and IPv6.
    Everywhere,
    /// 127.0.0.1 only, and the relay.
    Loopback,
    /// The relay only: no direct path can be found.
    #[cfg(test)]
    RelayOnly,
}

/// How to reach a paired computer over the internet, as it told us.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Peer {
    pub key: [u8; 32],
    /// Its relay; `None` when it uses servers that look keys up (n0's), or
    /// had the internet off when it said.
    pub relay: Option<String>,
}

/// Where the relay (and lookup) servers are, from the settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Servers {
    /// number 0's public servers, for trying Otherdesk out.
    N0,
    /// One relay server of our own.
    Relay(RelayUrl),
}

impl Servers {
    /// Reads the settings value: `None` when the internet is off.
    pub fn parse(setting: Option<&str>) -> Result<Option<Servers>, String> {
        match setting.map(str::trim) {
            None | Some("") => Ok(None),
            Some(N0_SERVERS) => Ok(Some(Servers::N0)),
            Some(typed) => {
                // `relay.example.com` is as good as `https://relay.example.com`.
                let url = if typed.contains("://") { typed.to_owned() } else { format!("https://{typed}") };
                let wrong = |why: String| format!("`{typed}` isn't a relay address like relay.example.com ({why})");
                let url = url.parse::<RelayUrl>().map_err(|e| wrong(e.to_string()))?;
                match url.scheme() {
                    "https" | "http" if url.host_str().is_some_and(|h| !h.is_empty()) => Ok(Some(Servers::Relay(url))),
                    "https" | "http" => Err(wrong("no server name".into())),
                    other => Err(wrong(format!("`{other}://` isn't https"))),
                }
            }
        }
    }

    /// The relay to tell paired computers, if it is one of our own.
    fn relay(&self) -> Option<String> {
        match self {
            Servers::Relay(url) => Some(url.to_string()),
            Servers::N0 => None,
        }
    }
}

/// How this computer's connection to its relay is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Connected: paired computers can find this one.
    Online,
    /// Not connected yet, and it may still be on its way.
    Connecting,
    /// Not connected, and why: the relay didn't answer, or turned this
    /// computer away. It keeps trying.
    Failing(String),
}

/// Finds the paired computer an iroh key belongs to.
pub(crate) type DeviceOf = Box<dyn Fn(&[u8; 32]) -> Option<DeviceId> + Send + Sync>;

/// What the rest of Otherdesk does with what arrives.
pub(crate) struct Handlers {
    /// The paired computer an iroh key belongs to, if any.
    pub device_of: DeviceOf,
    /// A paired computer opened a connection to Otherdesk: run it as if it
    /// had come in on the listening port. Called on a thread of its own.
    pub incoming: Box<dyn Fn(DeviceId, TcpStream) + Send + Sync>,
    /// Where the screen host listens on this computer.
    pub screen_port: u16,
    /// Something to show changed: the path a connection takes (see
    /// [`Internet::path`]), or whether the relay has us ([`Internet::reach`]).
    pub changed: Box<dyn Fn() + Send + Sync>,
}

pub(crate) struct Internet {
    /// Taken only when dropped.
    rt: Option<tokio::runtime::Runtime>,
    endpoint: Endpoint,
    servers: Servers,
    started: Instant,
    handlers: Arc<Handlers>,
    /// The live connection to each computer, whichever side dialed: streams
    /// both ways go over it.
    conns: Arc<Mutex<HashMap<EndpointId, Connection>>>,
}

/// This computer's iroh key: derived from its device key, so it never
/// changes and needs no file of its own.
pub(crate) fn secret_key(me: &Identity) -> SecretKey {
    let mut hash = Sha256::new();
    hash.update(b"otherdesk internet key");
    hash.update(me.private_key());
    SecretKey::from_bytes(&hash.finalize().into())
}

impl Peer {
    /// What paired computers need to reach this computer, with the servers
    /// its settings name (`None` while the internet is off): the key is the
    /// same either way, so they can be told before it is ever turned on.
    pub fn here(me: &Identity, servers: Option<&Servers>) -> Peer {
        Peer { key: *secret_key(me).public().as_bytes(), relay: servers.and_then(Servers::relay) }
    }
}

impl Internet {
    /// Starts listening for paired computers on the internet.
    pub fn start(me: &Identity, servers: Servers, bind: Bind, handlers: Handlers) -> io::Result<Arc<Internet>> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("otherdesk-internet")
            .enable_all()
            .build()?;
        let transport = QuicTransportConfig::builder()
            .keep_alive_interval(KEEP_ALIVE)
            .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().map_err(io::Error::other)?))
            .build();
        let mut builder = match &servers {
            Servers::N0 => Endpoint::builder(presets::N0),
            Servers::Relay(url) => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::custom([url.clone()])),
        };
        builder = builder.secret_key(secret_key(me)).alpns(vec![ALPN.to_vec()]).transport_config(transport);
        match bind {
            Bind::Everywhere => {}
            Bind::Loopback => {
                builder = builder
                    .clear_ip_transports()
                    .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                    .map_err(io::Error::other)?;
            }
            #[cfg(test)]
            Bind::RelayOnly => builder = builder.clear_ip_transports(),
        }
        // Tests run a relay on this computer, with a certificate of its own.
        #[cfg(test)]
        if bind != Bind::Everywhere {
            builder = builder.ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify());
        }
        let endpoint = rt.block_on(builder.bind()).map_err(io::Error::other)?;
        let handlers = Arc::new(handlers);
        let internet = Arc::new(Internet {
            rt: Some(rt),
            endpoint,
            servers,
            started: Instant::now(),
            handlers: handlers.clone(),
            conns: Arc::default(),
        });

        let endpoint = internet.endpoint.clone();
        let conns = internet.conns.clone();
        internet.rt().spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let handlers = handlers.clone();
                let conns = conns.clone();
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    let Some(device) = (handlers.device_of)(conn.remote_id().as_bytes()) else {
                        conn.close(1u32.into(), b"not paired");
                        return;
                    };
                    adopt(conn, device, handlers, conns);
                });
            }
        });
        // The relay taking us, losing us or never answering shows in the
        // settings.
        let mut relays = internet.endpoint.home_relay_status().stream();
        let told = internet.handlers.clone();
        internet.rt().spawn(async move {
            let late = tokio::time::sleep(RELAY_GRACE);
            tokio::pin!(late);
            let mut waited = false;
            loop {
                tokio::select! {
                    status = relays.next() => if status.is_none() { return },
                    () = &mut late, if !waited => waited = true,
                }
                (told.changed)();
            }
        });
        Ok(internet)
    }

    fn rt(&self) -> &tokio::runtime::Runtime {
        self.rt.as_ref().expect("the runtime lives as long as the endpoint")
    }

    /// Whether this computer is reachable: connected to its relay.
    pub fn reach(&self) -> Reach {
        let relays = self.endpoint.home_relay_status().get();
        if relays.iter().any(|r| r.is_connected()) {
            return Reach::Online;
        }
        let server = match &self.servers {
            Servers::Relay(url) => url.host_str().unwrap_or("the relay").to_owned(),
            Servers::N0 => "number 0's servers".to_owned(),
        };
        // The first line says what went wrong; the rest, where in iroh.
        let why = relays.iter().find_map(|r| r.last_error()).map(ToString::to_string);
        match why.as_deref().and_then(|w| w.lines().next()).map(str::trim).filter(|w| !w.is_empty()) {
            Some(why) => Reach::Failing(format!("can't reach {server} ({why})")),
            // No relay answered at all: a wrong address, a server that is
            // down, or no internet here.
            None if self.started.elapsed() >= RELAY_GRACE => Reach::Failing(format!("can't reach {server}")),
            None => Reach::Connecting,
        }
    }

    /// The path the connection to the computer with iroh key `peer` takes
    /// now, if connected.
    pub fn path(&self, peer: &[u8; 32]) -> Option<Path> {
        let key = EndpointId::from_bytes(peer).ok()?;
        let conn = self.conns.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned()?;
        let paths = conn.paths();
        let selected = paths.iter().find(|p| p.is_selected())?;
        match selected.remote_addr() {
            TransportAddr::Relay(_) => Some(Path::Relay),
            TransportAddr::Ip(addr) => Some(Path::Direct(addr.ip())),
            _ => None,
        }
    }

    /// Opens a connection to computer `peer`'s Otherdesk or screen host,
    /// dialing it first if there is no connection to it yet.
    pub fn open(&self, device: DeviceId, peer: &Peer, target: Target, timeout: Duration) -> io::Result<TcpStream> {
        let key = EndpointId::from_bytes(&peer.key)
            .map_err(|_| io::Error::other("that computer's internet key is damaged"))?;
        let mut addr = EndpointAddr::new(key);
        if let Some(relay) = &peer.relay
            && let Ok(url) = relay.parse::<RelayUrl>()
        {
            addr = addr.with_relay_url(url);
        }
        // Ours too: it said its relay when they last met, which may be before
        // it had one, or another one. Computers that work together share one.
        if let Servers::Relay(ours) = &self.servers {
            addr = addr.with_relay_url(ours.clone());
        }
        let open = async {
            let existing = self.conns.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
            let conn = match existing.filter(|c| c.close_reason().is_none()) {
                Some(c) => c,
                None => {
                    let conn = self.endpoint.connect(addr, ALPN).await.map_err(io::Error::other)?;
                    adopt(conn.clone(), device, self.handlers.clone(), self.conns.clone());
                    conn
                }
            };
            let (mut send, recv) = conn.open_bi().await.map_err(io::Error::other)?;
            // Streams only reach the other side once something is sent on them.
            send.write_all(&[target as u8]).await.map_err(io::Error::other)?;
            let (mine, theirs) = loopback_pair()?;
            tokio::spawn(join(theirs, send, recv));
            Ok(mine)
        };
        self.rt()
            .block_on(async { tokio::time::timeout(timeout, open).await })
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the computer didn't answer over the internet"))?
    }

    /// Closes every connection. Waits a moment for the other computers to
    /// be told.
    pub fn close(&self) {
        let endpoint = self.endpoint.clone();
        self.rt().block_on(async {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, endpoint.close()).await;
        });
    }
}

impl Drop for Internet {
    fn drop(&mut self) {
        // Without waiting: this may run on one of the runtime's own threads.
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

/// Keeps `conn` as the connection to `device`, and serves the streams it
/// opens to us until it closes.
fn adopt(
    conn: Connection,
    device: DeviceId,
    handlers: Arc<Handlers>,
    conns: Arc<Mutex<HashMap<EndpointId, Connection>>>,
) {
    let key = conn.remote_id();
    conns.lock().unwrap_or_else(|e| e.into_inner()).insert(key, conn.clone());
    let watched = conn.clone();
    let told = handlers.clone();
    tokio::spawn(async move {
        let mut paths = watched.paths_stream();
        let mut last = None;
        while let Some(now) = paths.next().await {
            let selected = now.iter().find(|p| p.is_selected()).map(|p| p.remote_addr().clone());
            if selected != last {
                last = selected;
                (told.changed)();
            }
        }
    });
    tokio::spawn(async move {
        while let Ok((send, mut recv)) = conn.accept_bi().await {
            let handlers = handlers.clone();
            tokio::spawn(async move {
                let mut target = [0u8; 1];
                if recv.read_exact(&mut target).await.is_err() {
                    return;
                }
                match target[0] {
                    t if t == Target::Main as u8 => {
                        let Ok((mine, theirs)) = loopback_pair() else { return };
                        let incoming = handlers.clone();
                        std::thread::Builder::new()
                            .name("otherdesk-peer".into())
                            .spawn(move || (incoming.incoming)(device, mine))
                            .ok();
                        join(theirs, send, recv).await;
                    }
                    t if t == Target::Screen as u8 => {
                        let Ok(host) = TcpStream::connect((Ipv4Addr::LOCALHOST, handlers.screen_port)) else {
                            return;
                        };
                        join(host, send, recv).await;
                    }
                    _ => {}
                }
            });
        }
        let mut conns = conns.lock().unwrap_or_else(|e| e.into_inner());
        if conns.get(&key).is_some_and(|c| c.stable_id() == conn.stable_id()) {
            conns.remove(&key);
        }
    });
}

/// Two ends of one TCP connection on 127.0.0.1.
fn loopback_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let ours = TcpStream::connect(listener.local_addr()?)?;
    let from = ours.local_addr()?;
    loop {
        // Anything else on this computer that connects first is dropped.
        let (theirs, addr) = listener.accept()?;
        if addr == from {
            ours.set_nodelay(true)?;
            theirs.set_nodelay(true)?;
            return Ok((ours, theirs));
        }
    }
}

/// Copies between a local TCP connection and a QUIC stream both ways until
/// both are done; each side's end of data (or failure) is passed on.
async fn join(tcp: TcpStream, mut send: SendStream, mut recv: RecvStream) {
    if tcp.set_nonblocking(true).is_err() {
        return;
    }
    let Ok(tcp) = tokio::net::TcpStream::from_std(tcp) else { return };
    let (mut from_tcp, mut to_tcp) = tcp.into_split();
    let up = async {
        if tokio::io::copy(&mut from_tcp, &mut send).await.is_ok() {
            let _ = send.finish();
        } else {
            let _ = send.reset(0u32.into());
        }
    };
    let down = async {
        let _ = tokio::io::copy(&mut recv, &mut to_tcp).await;
        let _ = to_tcp.shutdown().await;
    };
    tokio::join!(up, down);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_relay_setting_is_read_as_people_type_it() {
        let relay = |s: &str| match Servers::parse(Some(s)) {
            Ok(Some(Servers::Relay(url))) => Ok(url.to_string()),
            Ok(other) => Err(format!("{other:?}")),
            Err(why) => Err(why),
        };
        assert_eq!(Servers::parse(None), Ok(None));
        assert_eq!(Servers::parse(Some("  ")), Ok(None));
        assert_eq!(Servers::parse(Some("n0")), Ok(Some(Servers::N0)));
        assert_eq!(relay("https://relay.example.com").unwrap(), "https://relay.example.com/");
        // The address alone, as it is said aloud, with or without a port.
        assert_eq!(relay(" relay.example.com ").unwrap(), "https://relay.example.com/");
        assert_eq!(relay("relay.example.com:8443").unwrap(), "https://relay.example.com:8443/");
        assert_eq!(relay("http://127.0.0.1:3340").unwrap(), "http://127.0.0.1:3340/");
        for wrong in ["not a url", "ftp://relay.example.com", "https://"] {
            assert!(relay(wrong).unwrap_err().contains("isn't a relay address"), "{wrong}");
        }
    }

    #[test]
    fn this_computer_has_one_key_whatever_its_servers() {
        let home = tempfile::tempdir().unwrap();
        let me = Identity::load_or_create(home.path(), "desk-a".into()).unwrap();
        let off = Peer::here(&me, None);
        let ours = Servers::parse(Some("relay.example.com")).unwrap().unwrap();
        let on = Peer::here(&me, Some(&ours));
        assert_eq!(off.key, on.key);
        assert_eq!((off.relay, on.relay.as_deref()), (None, Some("https://relay.example.com/")));
        assert_eq!(Peer::here(&me, Some(&Servers::N0)), Peer { key: off.key, relay: None });
    }
}
