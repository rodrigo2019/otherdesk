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
//!
//! Two paired computers that never told each other (they last connected on
//! an Otherdesk that didn't say, or one of them forgot) still find each
//! other, without meeting on a local network again: each waits for the other
//! at a *meeting point*, an iroh key both work out from their device keys
//! and no one else can ([`Internet::wait_for`]). The one that goes there
//! ([`Internet::meet`]) proves it is the paired computer, and the two say
//! their iroh keys and relays as they would have once connected.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh::endpoint::{
    Builder, ConnectError, ConnectingError, Connection, ConnectionError, QuicTransportConfig, RecvStream, SendStream,
    presets,
};
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr, Watcher};
use n0_future::StreamExt;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::bridge::{Bridge, Lookup, Way};
use crate::identity::{DeviceId, Identity};

/// The protocol name both ends of an iroh connection must agree on.
const ALPN: &[u8] = b"otherdesk/1";
/// The protocol name at a meeting point.
const MEET_ALPN: &[u8] = b"otherdesk-meet/1";
/// What a connection is closed with when the iroh key it came from isn't a
/// paired computer's.
const NOT_PAIRED: u32 = 1;
/// How long the few bytes said at a meeting point may take, both ways.
const MEET_TIMEOUT: Duration = Duration::from_secs(10);
/// The most either computer says there: 32 bytes and a relay's address.
const MEET_MOST: usize = 1024;
/// Keeps connections (and NAT mappings) alive while idle, and notices a
/// computer that went away.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the screen host may take to take a connection, on this same
/// computer: at once, if it runs.
const SCREEN_HOST_TIMEOUT: Duration = Duration::from_secs(1);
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
    /// A paired computer came to its meeting point and said how to reach
    /// it. It is told how to reach this one only after this returns, and
    /// dials at once.
    pub met: Box<dyn Fn(DeviceId, Peer) + Send + Sync>,
    /// Something to show changed: the path a connection takes (see
    /// [`Internet::path`]), or whether the relay has us ([`Internet::reach`]).
    pub changed: Box<dyn Fn() + Send + Sync>,
}

pub(crate) struct Internet {
    /// Taken only when dropped.
    rt: Option<tokio::runtime::Runtime>,
    endpoint: Endpoint,
    /// This computer's device ID.
    me: DeviceId,
    servers: Servers,
    bind: Bind,
    /// The way to the relay, through this network's proxy if it has one.
    bridge: Bridge,
    started: Instant,
    handlers: Arc<Handlers>,
    /// The meeting points this computer waits at, each for one paired
    /// computer that hasn't said its iroh key.
    meetings: Mutex<HashMap<DeviceId, Endpoint>>,
    closed: AtomicBool,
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
    /// Starts listening for paired computers on the internet, reaching the
    /// servers through the proxies `lookup` says.
    pub fn start(
        me: &Identity,
        servers: Servers,
        bind: Bind,
        lookup: Lookup,
        handlers: Handlers,
    ) -> io::Result<Arc<Internet>> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("otherdesk-internet")
            .enable_all()
            .build()?;
        let transport = QuicTransportConfig::builder()
            .keep_alive_interval(KEEP_ALIVE)
            .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().map_err(io::Error::other)?))
            .build();
        let bridge = rt.block_on(Bridge::start(lookup))?;
        let mut builder = endpoint_on(&servers, bind, &bridge, secret_key(me), ALPN).transport_config(transport);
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
        let endpoint = rt.block_on(builder.bind()).map_err(io::Error::other)?;
        let handlers = Arc::new(handlers);
        let internet = Arc::new(Internet {
            rt: Some(rt),
            endpoint,
            me: me.id,
            servers,
            bind,
            bridge,
            started: Instant::now(),
            handlers: handlers.clone(),
            meetings: Mutex::default(),
            closed: AtomicBool::new(false),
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
                        conn.close(NOT_PAIRED.into(), b"not paired");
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
        // The proxy said why itself.
        let way = self.bridge.way();
        if let Some(Way::Refused(why)) = way {
            return Reach::Failing(format!("can't reach {server} ({why})"));
        }
        let failing = |why: String| {
            // It let us through, or seemed to: what it doesn't allow it can
            // also answer itself, in the server's place.
            let proxied =
                if way == Some(Way::Proxied) { " through this network's proxy, which may not allow it" } else { "" };
            Reach::Failing(format!("can't reach {server}{proxied}{why}"))
        };
        // The first line says what went wrong; the rest, where in iroh.
        let why = relays.iter().find_map(|r| r.last_error()).map(ToString::to_string);
        match why.as_deref().and_then(|w| w.lines().next()).map(str::trim).filter(|w| !w.is_empty()) {
            Some(why) => failing(format!(" ({why})")),
            // No relay answered at all: a wrong address, a server that is
            // down, or no internet here.
            None if self.started.elapsed() >= RELAY_GRACE => failing(String::new()),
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
    /// dialing it first if there is no connection to it yet. The error is
    /// `PermissionDenied` when that computer answered and turned this one
    /// away: it doesn't know this one's iroh key.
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
                    let dialed = self.endpoint.connect(addr, ALPN).await;
                    let conn = dialed.map_err(|e| unanswered(turned_away_dialing(&e), e))?;
                    adopt(conn.clone(), device, self.handlers.clone(), self.conns.clone());
                    conn
                }
            };
            let stream = async {
                let (mut send, recv) = conn.open_bi().await.map_err(io::Error::other)?;
                // Streams only reach the other side once something is sent on them.
                send.write_all(&[target as u8]).await.map_err(io::Error::other)?;
                Ok::<_, io::Error>((send, recv))
            };
            let (send, recv) =
                stream.await.map_err(|e| unanswered(conn.close_reason().is_some_and(|why| turned_away(&why)), e))?;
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
        self.closed.store(true, Ordering::SeqCst);
        let mut closing = vec![self.endpoint.clone()];
        closing.extend(self.meetings.lock().unwrap_or_else(|e| e.into_inner()).drain().map(|(_, point)| point));
        self.rt().block_on(async {
            let all = async {
                for endpoint in closing {
                    endpoint.close().await;
                }
            };
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, all).await;
        });
    }

    /// The paired computers this one waits for at a meeting point.
    #[cfg(test)]
    pub fn waiting(&self) -> Vec<DeviceId> {
        self.meetings.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect()
    }

    /// How to reach this computer, as said at a meeting point.
    fn here(&self) -> Peer {
        Peer { key: *self.endpoint.id().as_bytes(), relay: self.servers.relay() }
    }

    /// Waits at a meeting point for each of `unknown`, the paired computers
    /// that haven't said their iroh key, and stops waiting for every other.
    /// `shared` gives the secret this computer has with one of them
    /// ([`Identity::shared_secret`]). Not for one of the runtime's threads.
    pub fn wait_for(&self, unknown: &[DeviceId], shared: impl Fn(&DeviceId) -> Option<[u8; 32]>) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let mut meetings = self.meetings.lock().unwrap_or_else(|e| e.into_inner());
        meetings.retain(|id, point| {
            let wanted = unknown.contains(id);
            if !wanted {
                let point = point.clone();
                self.rt().spawn(async move { point.close().await });
            }
            wanted
        });
        for id in unknown {
            if meetings.contains_key(id) {
                continue;
            }
            let Some(shared) = shared(id) else { continue };
            match self.meeting_point(*id, shared) {
                Ok(point) => {
                    meetings.insert(*id, point);
                }
                Err(e) => eprintln!("otherdesk: can't wait for a paired computer on the internet: {e}"),
            }
        }
    }

    /// Starts waiting at the meeting point for `peer`.
    fn meeting_point(&self, peer: DeviceId, shared: [u8; 32]) -> io::Result<Endpoint> {
        // A few bytes, once: through the relay, with no direct path looked
        // for (nor ports opened on the router for it).
        let builder =
            endpoint_on(&self.servers, self.bind, &self.bridge, meeting_key(&shared, &self.me, &peer), MEET_ALPN)
                .clear_ip_transports();
        let point = self.rt().block_on(builder.bind()).map_err(io::Error::other)?;
        let (me, ours, handlers) = (self.me, self.here(), self.handlers.clone());
        let waiting = point.clone();
        self.rt().spawn(async move {
            while let Some(incoming) = waiting.accept().await {
                let (ours, handlers, at) = (ours.clone(), handlers.clone(), waiting.id());
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    let met = answer(&conn, &shared, me, peer, at, &ours, handlers);
                    if !matches!(tokio::time::timeout(MEET_TIMEOUT, met).await, Ok(Some(()))) {
                        conn.close(NOT_PAIRED.into(), b"not paired");
                    }
                });
            }
        });
        Ok(point)
    }

    /// Goes to the meeting point where paired computer `peer` waits for
    /// this one, and comes back with how to reach it; it has by then kept
    /// how to reach this computer. Fails when no one waits there: `peer`
    /// knows this computer's iroh key already, isn't on the internet, or
    /// runs an Otherdesk without meeting points.
    pub fn meet(&self, peer: DeviceId, shared: &[u8; 32]) -> io::Result<Peer> {
        let at = meeting_key(shared, &peer, &self.me).public();
        let proof = meeting_proof(shared, &peer, &self.me, &self.endpoint.id(), &at);
        self.meet_at(at, &greeting(&proof, self.servers.relay().as_deref()))
    }

    /// Says `said` at meeting point `at`, and reads the answer.
    pub(crate) fn meet_at(&self, at: EndpointId, said: &[u8]) -> io::Result<Peer> {
        let mut addr = EndpointAddr::new(at);
        // Computers that work together share a relay: it waits at ours.
        if let Servers::Relay(ours) = &self.servers {
            addr = addr.with_relay_url(ours.clone());
        }
        let meet = async {
            let conn = self.endpoint.connect(addr, MEET_ALPN).await.map_err(io::Error::other)?;
            let (mut send, mut recv) = conn.open_bi().await.map_err(io::Error::other)?;
            send.write_all(said).await.map_err(io::Error::other)?;
            send.finish().map_err(io::Error::other)?;
            let answer = recv.read_to_end(MEET_MOST).await.map_err(io::Error::other)?;
            conn.close(0u32.into(), b"met");
            let (key, relay) = answer
                .split_at_checked(32)
                .ok_or_else(|| io::Error::other("it wasn't said how to reach that computer"))?;
            Ok(Peer { key: key.try_into().expect("split at 32 bytes"), relay: relay_said(relay) })
        };
        self.rt()
            .block_on(async { tokio::time::timeout(MEET_TIMEOUT, meet).await })
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no one waits at the meeting point"))?
    }
}

/// An endpoint on `servers` with `secret` as its iroh key, not bound yet.
fn endpoint_on(servers: &Servers, bind: Bind, bridge: &Bridge, secret: SecretKey, alpn: &[u8]) -> Builder {
    let builder = match servers {
        Servers::N0 => Endpoint::builder(presets::N0),
        Servers::Relay(url) => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::custom([url.clone()])),
    };
    let builder = builder.secret_key(secret).alpns(vec![alpn.to_vec()]).ca_tls_config(trusted());
    // A relay without HTTPS is one being tried out, on this network.
    let builder = match servers {
        Servers::Relay(url) if url.scheme() == "http" => builder,
        _ => builder.proxy_url(bridge.url.parse().expect("the bridge's address is one")),
    };
    // Tests run a relay on this computer, with a certificate of its own.
    #[cfg(test)]
    let builder =
        if bind != Bind::Everywhere { builder.ca_tls_config(CaTlsConfig::insecure_skip_verify()) } else { builder };
    #[cfg(not(test))]
    let _ = bind;
    builder
}

/// Whose certificates the servers may show: those the web trusts, and those
/// Windows does here, such as a company's whose proxy reads what goes by. It
/// reads nothing of ours: what paired computers say is encrypted between
/// them, inside.
fn trusted() -> CaTlsConfig {
    CaTlsConfig::custom_server_cert_verifier(Arc::new(|crypto| {
        // Windows alone isn't enough: it gets the web's authorities one by
        // one as they are first needed, which this check doesn't wait for.
        Ok(Arc::new(Either {
            web: CaTlsConfig::embedded().server_cert_verifier(crypto.clone())?,
            here: CaTlsConfig::system().server_cert_verifier(crypto)?,
        }))
    }))
}

/// Takes a certificate that either of two verifiers does.
#[derive(Debug)]
struct Either {
    web: Arc<dyn ServerCertVerifier>,
    here: Arc<dyn ServerCertVerifier>,
}

impl ServerCertVerifier for Either {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let by = |v: &Arc<dyn ServerCertVerifier>| {
            v.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        };
        by(&self.web).or_else(|_| by(&self.here))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.web.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.web.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.web.supported_verify_schemes()
    }
}

/// The iroh key of the meeting point where `waits` waits for `comes`: both
/// work it out from the secret only they share, and it is another one for
/// every two computers and each way round.
pub(crate) fn meeting_key(shared: &[u8; 32], waits: &DeviceId, comes: &DeviceId) -> SecretKey {
    let mut hash = Sha256::new();
    hash.update(b"otherdesk meeting point");
    hash.update(shared);
    hash.update(waits.0);
    hash.update(comes.0);
    SecretKey::from_bytes(&hash.finalize().into())
}

/// What `comes` shows at meeting point `at`: that the iroh key it came
/// with, `key`, is the paired computer's. Anyone can find out where a
/// meeting point is (the relay sees its key); only the two computers can
/// make this.
pub(crate) fn meeting_proof(
    shared: &[u8; 32],
    waits: &DeviceId,
    comes: &DeviceId,
    key: &EndpointId,
    at: &EndpointId,
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"otherdesk meeting proof");
    hash.update(shared);
    hash.update(waits.0);
    hash.update(comes.0);
    hash.update(key.as_bytes());
    hash.update(at.as_bytes());
    hash.finalize().into()
}

/// What one computer says at a meeting point: 32 bytes (the proof from the
/// one that comes, the iroh key from the one that waits), then its relay's
/// address if it has one of its own.
pub(crate) fn greeting(first: &[u8; 32], relay: Option<&str>) -> Vec<u8> {
    let mut said = first.to_vec();
    said.extend_from_slice(relay.unwrap_or_default().as_bytes());
    said
}

/// The relay in a [`greeting`], if there is one and it is an address.
fn relay_said(relay: &[u8]) -> Option<String> {
    let relay = std::str::from_utf8(relay).ok()?;
    relay.parse::<RelayUrl>().ok().map(|_| relay.to_owned())
}

/// The waiting side of a meeting: checks that whoever came is `peer`, keeps
/// how to reach it, and says how to reach this computer.
async fn answer(
    conn: &Connection,
    shared: &[u8; 32],
    me: DeviceId,
    peer: DeviceId,
    at: EndpointId,
    ours: &Peer,
    handlers: Arc<Handlers>,
) -> Option<()> {
    let (mut send, mut recv) = conn.accept_bi().await.ok()?;
    let said = recv.read_to_end(MEET_MOST).await.ok()?;
    let (proof, relay) = said.split_at_checked(32)?;
    let key = conn.remote_id();
    let expected = meeting_proof(shared, &me, &peer, &key, &at);
    // Compared whole, wherever they differ.
    if proof.iter().zip(expected).fold(0u8, |differ, (a, b)| differ | (a ^ b)) != 0 {
        return None;
    }
    let theirs = Peer { key: *key.as_bytes(), relay: relay_said(relay) };
    // Kept before it is answered: it dials as soon as it knows where.
    tokio::task::spawn_blocking(move || (handlers.met)(peer, theirs)).await.ok()?;
    send.write_all(&greeting(&ours.key, ours.relay.as_deref())).await.ok()?;
    send.finish().ok()?;
    // Until it has read that and hung up.
    conn.closed().await;
    Some(())
}

/// Whether a connection ended because the other computer doesn't know the
/// iroh key this one came with.
fn turned_away(why: &ConnectionError) -> bool {
    matches!(why, ConnectionError::ApplicationClosed(close) if close.error_code == NOT_PAIRED.into())
}

/// [`turned_away`], for a connection that ended while it was being made.
fn turned_away_dialing(e: &ConnectError) -> bool {
    match e {
        ConnectError::Connection { source, .. } => turned_away(source),
        ConnectError::Connecting { source: ConnectingError::ConnectionError { source, .. }, .. } => turned_away(source),
        _ => false,
    }
}

/// The error for a computer that didn't take a connection; `away` when it
/// answered and turned this one away.
fn unanswered(away: bool, e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::new(if away { io::ErrorKind::PermissionDenied } else { io::ErrorKind::Other }, e)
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
                        let Ok(host) = screen_host(handlers.screen_port).await else { return };
                        // The watcher's replies (each picture's ACK, input)
                        // are small: held back for more, they stall the
                        // pictures most as motion starts.
                        if host.set_nodelay(true).is_err() {
                            return;
                        }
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

/// Connects to this computer's screen host. Without holding up everything
/// else on the runtime: Windows takes seconds to say nothing listens there.
async fn screen_host(port: u16) -> io::Result<TcpStream> {
    let connecting = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    tokio::time::timeout(SCREEN_HOST_TIMEOUT, connecting).await??.into_std()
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
    fn a_meeting_point_is_where_both_look_and_no_one_else() {
        let homes: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let [a, b, c] = [0, 1, 2].map(|i| Identity::load_or_create(homes[i].path(), "x".into()).unwrap());
        let (ab, ba) = (a.shared_secret(&b.id).unwrap(), b.shared_secret(&a.id).unwrap());
        // Where A waits for B, as each of them works it out.
        let at = meeting_key(&ab, &a.id, &b.id).public();
        assert_eq!(at, meeting_key(&ba, &a.id, &b.id).public());
        // Not where B waits for A, nor where A waits for C.
        assert_ne!(at, meeting_key(&ab, &b.id, &a.id).public());
        assert_ne!(at, meeting_key(&a.shared_secret(&c.id).unwrap(), &a.id, &c.id).public());
        // C knows both IDs, and still looks somewhere else.
        assert_ne!(at, meeting_key(&c.shared_secret(&a.id).unwrap(), &a.id, &b.id).public());

        // The proof is B's, for the key it comes with, there.
        let (key, another) = (secret_key(&b).public(), secret_key(&c).public());
        let proof = meeting_proof(&ba, &a.id, &b.id, &key, &at);
        assert_eq!(proof, meeting_proof(&ab, &a.id, &b.id, &key, &at));
        assert_ne!(proof, meeting_proof(&ab, &a.id, &b.id, &another, &at));
        assert_ne!(proof, meeting_proof(&ab, &a.id, &b.id, &key, &another));
        assert_ne!(proof, meeting_proof(&c.shared_secret(&a.id).unwrap(), &a.id, &b.id, &key, &at));
    }

    #[test]
    fn what_is_said_at_a_meeting_point_is_read_back() {
        let said = greeting(&[7; 32], Some("https://relay.example.com/"));
        let (first, relay) = said.split_at(32);
        assert_eq!((first, relay_said(relay).as_deref()), (&[7u8; 32][..], Some("https://relay.example.com/")));
        // No relay of its own, or something that isn't an address.
        assert_eq!(greeting(&[7; 32], None).len(), 32);
        assert_eq!(relay_said(b""), None);
        assert_eq!(relay_said(b"not an address"), None);
        assert_eq!(relay_said(&[0xff, 0xfe]), None);
    }

    #[test]
    fn a_screen_host_that_is_not_there_holds_nothing_up() {
        let nowhere = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let listening = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        // One thread for everything: whatever blocks it blocks all.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let start = Instant::now();
            let trying = tokio::spawn(screen_host(nowhere));
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(start.elapsed() < SCREEN_HOST_TIMEOUT / 2, "held up for {:?}", start.elapsed());
            assert!(trying.await.unwrap().is_err());
            assert!(start.elapsed() < SCREEN_HOST_TIMEOUT * 2);
            assert!(screen_host(listening.local_addr().unwrap().port()).await.is_ok());
        });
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
