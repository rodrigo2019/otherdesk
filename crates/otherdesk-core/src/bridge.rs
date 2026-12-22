//! The way out to the relay through the proxy this computer is set to use.
//!
//! iroh can go through a proxy, but only one it is told of as it starts,
//! that asks for nothing or for a password. Companies' ask for the person's
//! Windows sign-in, and come and go with a VPN. So iroh is given a proxy of
//! ours, on 127.0.0.1, that lives as long as it does: for each connection
//! it asks Windows which proxy to use, signs in to it, and joins the two.
//! With no proxy set, it connects straight to the server.
//!
//! Only iroh may use it (it would lend the person's sign-in to any program
//! here): it takes nothing without a password made up as it starts. A proxy
//! that says no is taken at its word: no other way around it is tried.

use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use iroh::SecretKey;
use otherdesk_platform::proxy::{Proxy, Scheme, SignIn};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

/// How long a server or proxy may take to connect, and to answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// How long Windows may take to say which proxy to use: looking for a setup
/// script on a network that has none can take long.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long what it said holds: a VPN may connect at any time.
const LOOKUP_HOLDS: Duration = Duration::from_secs(20);
/// Between one address of a server and the next, tried alongside.
const NEXT_ADDRESS: Duration = Duration::from_millis(250);
/// The longest head (request or answer) and refusal page read.
const MOST_HEAD: usize = 64 * 1024;
const MOST_PAGE: usize = 1024 * 1024;
/// Kerberos and NTLM take two or three rounds.
const MOST_ROUNDS: usize = 6;

/// Says which proxies to try for an address, best first; it may block.
pub(crate) type Lookup = Arc<dyn Fn(&str) -> Vec<Proxy> + Send + Sync>;

/// The proxies Windows is set to use.
pub(crate) fn system_proxies() -> Lookup {
    Arc::new(|url| otherdesk_platform::proxy::proxies_for(url).unwrap_or_default())
}

/// How the last connection went out, or why it didn't.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Way {
    /// Straight to the server.
    Direct,
    /// Through this network's proxy.
    Proxied,
    /// The proxy didn't let it through: why.
    Refused(String),
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) struct Bridge {
    /// Where iroh finds it, with the password.
    pub url: String,
    shared: Arc<Shared>,
}

struct Shared {
    lookup: Lookup,
    /// What the proxies were for each server, and when Windows said.
    known: tokio::sync::Mutex<Vec<(String, Instant, Vec<Proxy>)>>,
    way: Mutex<Option<Way>>,
    /// The `Proxy-Authorization` iroh shows.
    pass: String,
}

impl Bridge {
    /// Starts it, for as long as the runtime it is called on runs.
    pub async fn start(lookup: Lookup) -> io::Result<Bridge> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let password: String = SecretKey::generate().to_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let pass = format!("Basic {}", BASE64.encode(format!("otherdesk:{password}")));
        let shared = Arc::new(Shared { lookup, known: Default::default(), way: Mutex::default(), pass });
        let serving = shared.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((client, _)) => {
                        let shared = serving.clone();
                        tokio::spawn(async move { shared.serve(client).await });
                    }
                    // Out of sockets, say: there may be some again soon.
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
        Ok(Bridge { url: format!("http://otherdesk:{password}@127.0.0.1:{port}"), shared })
    }

    /// How the last connection went out; `None` before the first.
    pub fn way(&self) -> Option<Way> {
        lock(&self.shared.way).clone()
    }
}

impl Shared {
    async fn serve(&self, mut client: TcpStream) {
        let _ = client.set_nodelay(true);
        let Ok(Ok((head, _))) = timeout(CONNECT_TIMEOUT, read_head(&mut client)).await else { return };
        let mut words = head.start.split(' ');
        let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        if head.value("proxy-authorization") != Some(self.pass.as_str()) {
            let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
            return;
        }
        let target = target.rsplit_once(':').and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)));
        let (true, Some((host, port))) = (method == "CONNECT", target) else {
            let _ = client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await;
            return;
        };
        // iroh writes names from the root (`relay.example.com.`), which
        // proxies' lists of sites don't.
        match self.open(host.trim_end_matches('.'), port).await {
            Ok((mut server, early)) => {
                let opened = async {
                    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
                    client.write_all(&early).await?;
                    tokio::io::copy_bidirectional(&mut client, &mut server).await
                };
                let _ = opened.await;
            }
            Err(_) => {
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
            }
        }
    }

    /// A connection to the server at `host`, and what came of it already.
    async fn open(&self, host: &str, port: u16) -> io::Result<(TcpStream, Vec<u8>)> {
        for proxy in self.proxies(host, port).await {
            let Ok(server) = connect(&proxy.host, proxy.port).await else { continue };
            let tunnel = tunnel(server, &proxy, host, port).await;
            *lock(&self.way) = Some(match &tunnel {
                Ok(_) => Way::Proxied,
                Err(why) => Way::Refused(why.to_string()),
            });
            return tunnel;
        }
        // None set, or none there: one left in the settings by a program
        // that isn't running any more, say.
        *lock(&self.way) = Some(Way::Direct);
        Ok((connect(host, port).await?, Vec::new()))
    }

    async fn proxies(&self, host: &str, port: u16) -> Vec<Proxy> {
        let url = if host.contains(':') && !host.starts_with('[') {
            format!("https://[{host}]:{port}/")
        } else {
            format!("https://{host}:{port}/")
        };
        // One at a time: they would all wait for the same script.
        let mut known = self.known.lock().await;
        known.retain(|(_, at, _)| at.elapsed() < LOOKUP_HOLDS);
        if let Some((_, _, proxies)) = known.iter().find(|(of, ..)| *of == url) {
            return proxies.clone();
        }
        let (lookup, asked) = (self.lookup.clone(), url.clone());
        let looking = tokio::task::spawn_blocking(move || lookup(&asked));
        let proxies = timeout(LOOKUP_TIMEOUT, looking).await.ok().and_then(Result::ok).unwrap_or_default();
        known.push((url, Instant::now(), proxies.clone()));
        proxies
    }
}

/// Connects to `host`, trying its addresses one shortly after another and
/// keeping the first that answers: IPv6 may be there and lead nowhere.
async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let host = host.trim_start_matches('[').trim_end_matches(']').to_owned();
    let connecting = async {
        let (v6, v4): (Vec<_>, Vec<_>) =
            tokio::net::lookup_host((host.as_str(), port)).await?.partition(|a| a.is_ipv6());
        let mut addrs = Vec::new();
        let (mut v4, mut v6) = (v4.into_iter(), v6.into_iter());
        loop {
            let (a, b) = (v4.next(), v6.next());
            if a.is_none() && b.is_none() {
                break;
            }
            addrs.extend(a.into_iter().chain(b));
        }
        let mut dials = JoinSet::new();
        for (i, addr) in addrs.into_iter().enumerate() {
            dials.spawn(async move {
                tokio::time::sleep(NEXT_ADDRESS * i as u32).await;
                TcpStream::connect(addr).await
            });
        }
        let mut last = io::Error::from(io::ErrorKind::NotFound);
        while let Some(dialed) = dials.join_next().await {
            match dialed {
                Ok(Ok(tcp)) => return Ok(tcp),
                Ok(Err(e)) => last = e,
                Err(_) => {}
            }
        }
        Err(last)
    };
    let tcp = timeout(CONNECT_TIMEOUT, connecting).await.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

/// As the person running Otherdesk; in tests, as someone made up.
fn sign_in(scheme: Scheme, host: &str) -> otherdesk_platform::Result<SignIn> {
    if cfg!(test) { SignIn::as_someone(scheme, host) } else { SignIn::new(scheme, host) }
}

/// Has `proxy`, at the other end of `server`, connect us to `host`, signing
/// in if it asks. What fails says why, for the person to read.
async fn tunnel(mut server: TcpStream, proxy: &Proxy, host: &str, port: u16) -> io::Result<(TcpStream, Vec<u8>)> {
    let refused = |why: &str| io::Error::other(why.to_owned());
    let silent = || refused("this network's proxy didn't answer");
    let mut signing: Option<(Scheme, SignIn)> = None;
    let mut token: Option<Vec<u8>> = None;
    for _ in 0..MOST_ROUNDS {
        let mut request =
            format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: Keep-Alive\r\n");
        if let (Some((scheme, _)), Some(token)) = (&signing, &token) {
            request += &format!("Proxy-Authorization: {} {}\r\n", scheme.name(), BASE64.encode(token));
        }
        request += "\r\n";
        let (answer, rest) = timeout(ANSWER_TIMEOUT, async {
            server.write_all(request.as_bytes()).await?;
            read_head(&mut server).await
        })
        .await
        .map_err(|_| silent())?
        .map_err(|_| silent())?;

        let status = answer.start.split(' ').nth(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
        if (200..300).contains(&status) {
            return Ok((server, rest));
        }
        if status != 407 {
            return Err(refused(&format!("this network's proxy didn't allow it: {status}")));
        }

        // It wants to know who asks, or has a question for who does.
        let (scheme, mut sign_in, challenge) = match signing.take() {
            Some((scheme, sign_in)) => {
                let Some(challenge) = answer.challenge(scheme).filter(|c| !c.is_empty()) else {
                    return Err(refused("this network's proxy didn't take this computer's Windows sign-in"));
                };
                (scheme, sign_in, Some(challenge))
            }
            None => {
                let offered = [Scheme::Negotiate, Scheme::Ntlm].into_iter().find(|s| answer.challenge(*s).is_some());
                let Some(scheme) = offered else {
                    return Err(refused("this network's proxy asks for a password, not the Windows sign-in"));
                };
                let sign_in = sign_in(scheme, &proxy.host).map_err(io::Error::other)?;
                (scheme, sign_in, None)
            }
        };
        // The sign-in belongs to a connection: a new one only before it.
        if answer.closes() || skip_page(&mut server, &answer, rest).await.is_err() {
            if challenge.is_some() {
                return Err(refused("this network's proxy hung up during the sign-in"));
            }
            server = connect(&proxy.host, proxy.port).await.map_err(|_| silent())?;
        }
        let answered = tokio::task::spawn_blocking(move || {
            let token = sign_in.answer(challenge.as_deref());
            (sign_in, token)
        });
        let (sign_in, said) = answered.await.map_err(io::Error::other)?;
        token = Some(said.map_err(|e| refused(&format!("Windows couldn't sign in to this network's proxy: {e}")))?);
        signing = Some((scheme, sign_in));
    }
    Err(refused("this network's proxy didn't take this computer's Windows sign-in"))
}

/// The start of an HTTP message.
#[derive(Debug, Default)]
struct Head {
    /// The first line.
    start: String,
    fields: Vec<(String, String)>,
}

impl Head {
    fn values(&self, name: &str) -> impl Iterator<Item = &str> {
        self.fields.iter().filter(move |(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.values(name).next()
    }

    /// What it says to someone signing in by `scheme`: empty when it only
    /// offers it.
    fn challenge(&self, scheme: Scheme) -> Option<Vec<u8>> {
        self.values("proxy-authenticate").flat_map(|value| value.split(',')).find_map(|offer| {
            let (name, said) = offer.trim().split_once(' ').unwrap_or((offer.trim(), ""));
            name.eq_ignore_ascii_case(scheme.name()).then(|| BASE64.decode(said.trim()).unwrap_or_default())
        })
    }

    fn closes(&self) -> bool {
        let says = |what: &str| {
            ["connection", "proxy-connection"].iter().flat_map(|n| self.values(n)).any(|v| v.eq_ignore_ascii_case(what))
        };
        says("close") || (self.start.starts_with("HTTP/1.0") && !says("keep-alive"))
    }
}

/// Reads a head, and what came after it.
async fn read_head(from: &mut TcpStream) -> io::Result<(Head, Vec<u8>)> {
    let mut read = Vec::new();
    let end = loop {
        if let Some(end) = read.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if read.len() > MOST_HEAD {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if from.read_buf(&mut read).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    };
    let rest = read.split_off(end + 4);
    let text = String::from_utf8_lossy(&read);
    let mut lines = text.trim_end().split("\r\n");
    let start = lines.next().unwrap_or_default().to_owned();
    let field = |line: &str| line.split_once(':').map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()));
    Ok((Head { start, fields: lines.filter_map(field).collect() }, rest))
}

/// Reads past the page that comes with a refusal, to ask again on the same
/// connection.
async fn skip_page(from: &mut TcpStream, head: &Head, mut page: Vec<u8>) -> io::Result<()> {
    let chunked = head.value("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
    let length = head.value("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
    let reading = async {
        loop {
            let done = if chunked { chunks_end(&page)? } else { page.len() >= length };
            if done {
                return Ok(());
            }
            if page.len() > MOST_PAGE {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if from.read_buf(&mut page).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    };
    timeout(ANSWER_TIMEOUT, reading).await.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

/// Whether the last chunk of a chunked `page` is there.
fn chunks_end(page: &[u8]) -> io::Result<bool> {
    let wrong = || io::Error::from(io::ErrorKind::InvalidData);
    let line = |from: usize| page.get(from..)?.windows(2).position(|w| w == b"\r\n").map(|n| from + n);
    let mut at = 0;
    while let Some(end) = line(at) {
        let size = std::str::from_utf8(&page[at..end]).map_err(|_| wrong())?;
        let size = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16).map_err(|_| wrong())?;
        if size > MOST_PAGE {
            return Err(wrong());
        }
        at = end + 2;
        if size == 0 {
            // Fields may follow, then an empty line.
            while let Some(end) = line(at) {
                if end == at {
                    return Ok(true);
                }
                at = end + 2;
            }
            return Ok(false);
        }
        at += size + 2;
    }
    Ok(false)
}

/// Proxies like the ones companies have, on this computer.
#[cfg(test)]
pub(crate) mod testing {
    use std::io::{Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Asks {
        Nothing,
        /// The Windows sign-in, by NTLM; `closing` hangs up after the first
        /// refusal, as some do.
        Ntlm {
            closing: bool,
        },
        /// The same, and turns whoever it is away.
        NtlmAndRefuses,
        Password,
        /// Lets no one through.
        Forbids,
    }

    pub struct FakeProxy {
        pub at: SocketAddr,
        /// How many connections it let through.
        pub opened: Arc<AtomicUsize>,
    }

    impl FakeProxy {
        /// Every name leads to this computer.
        pub fn start(asks: Asks) -> FakeProxy {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let at = listener.local_addr().unwrap();
            let opened = Arc::new(AtomicUsize::new(0));
            let counting = opened.clone();
            std::thread::spawn(move || {
                for client in listener.incoming().map_while(Result::ok) {
                    let opened = counting.clone();
                    std::thread::spawn(move || serve(client, asks, &opened));
                }
            });
            FakeProxy { at, opened }
        }

        pub fn lookup(&self) -> Lookup {
            let proxy = Proxy { host: self.at.ip().to_string(), port: self.at.port() };
            Arc::new(move |_| vec![proxy.clone()])
        }
    }

    fn serve(mut client: TcpStream, asks: Asks, opened: &AtomicUsize) -> Option<()> {
        let mut challenged = false;
        loop {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                client.read_exact(&mut byte).ok()?;
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let target = head.strip_prefix("CONNECT ").expect("only CONNECT").split(' ').next().unwrap();
            let (host, port) = target.rsplit_once(':').unwrap();
            assert!(!host.ends_with('.'), "{host}");
            let token = head
                .lines()
                .find_map(|l| l.strip_prefix("Proxy-Authorization: NTLM "))
                .map(|t| BASE64.decode(t).unwrap());
            let step = token.as_ref().map(|t| {
                assert!(t.starts_with(b"NTLMSSP\0"));
                t[8]
            });
            let offer = "HTTP/1.1 407 Proxy Authentication Required\r\n";
            let answer = match (asks, step) {
                (Asks::Forbids, _) => "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_owned(),
                (Asks::Password, _) => {
                    format!("{offer}Proxy-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\n\r\n")
                }
                (Asks::Ntlm { closing: true }, None) => {
                    client
                        .write_all(format!("{offer}Proxy-Authenticate: NTLM\r\nConnection: close\r\n\r\n").as_bytes())
                        .ok()?;
                    return None;
                }
                (Asks::Ntlm { .. } | Asks::NtlmAndRefuses, None) => format!(
                    "{offer}Proxy-Authenticate: NTLM\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nsorry\r\n0\r\n\r\n"
                ),
                (Asks::Ntlm { .. } | Asks::NtlmAndRefuses, Some(1)) => {
                    challenged = true;
                    let challenge = BASE64.encode(ntlm_challenge());
                    format!("{offer}Proxy-Authenticate: NTLM {challenge}\r\nContent-Length: 5\r\n\r\nsorry")
                }
                (Asks::NtlmAndRefuses, _) => format!("{offer}Proxy-Authenticate: NTLM\r\nContent-Length: 0\r\n\r\n"),
                (Asks::Ntlm { .. }, step) => {
                    assert!(challenged && step == Some(3), "signed in over another connection: {step:?}");
                    String::new()
                }
                (Asks::Nothing, _) => String::new(),
            };
            if !answer.is_empty() {
                client.write_all(answer.as_bytes()).ok()?;
                continue;
            }
            let server = TcpStream::connect(("127.0.0.1", port.parse().unwrap())).ok()?;
            opened.fetch_add(1, Ordering::SeqCst);
            client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").ok()?;
            let (from, to) = (server.try_clone().unwrap(), client.try_clone().unwrap());
            std::thread::spawn(move || join(from, to));
            join(client, server);
            return None;
        }
    }

    fn join(mut from: TcpStream, mut to: TcpStream) {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Both);
        let _ = from.shutdown(Shutdown::Both);
    }

    /// A CHALLENGE_MESSAGE ([MS-NLMP] 2.2.1.2) from the domain "CORP".
    fn ntlm_challenge() -> Vec<u8> {
        let name: Vec<u8> = "CORP".encode_utf16().flat_map(u16::to_le_bytes).collect();
        // The domain's and the server's names, short and for DNS, and the time.
        let mut info = Vec::new();
        for kind in [2, 1, 4, 3] {
            info.extend([kind, 0, name.len() as u8, 0]);
            info.extend(&name);
        }
        info.extend([7, 0, 8, 0]);
        info.extend(0x01dc_7000_0000_0000_u64.to_le_bytes());
        info.extend([0; 4]);
        let field = |len: usize, at: usize| {
            let len = (len as u16).to_le_bytes();
            [len[0], len[1], len[0], len[1], at as u8, 0, 0, 0]
        };
        let mut m = b"NTLMSSP\0\x02\0\0\0".to_vec();
        m.extend(field(name.len(), 56));
        m.extend(0xe28a_8215_u32.to_le_bytes());
        m.extend(*b"01234567");
        m.extend([0; 8]);
        m.extend(field(info.len(), 56 + name.len()));
        m.extend([10, 0, 0, 0, 0, 0, 0, 15]);
        m.extend(name);
        m.extend(info);
        m
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::testing::{Asks, FakeProxy};
    use super::*;

    /// A server that says back what it hears, and its port.
    async fn echo() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut from, mut to) = tcp.split();
                    let _ = tokio::io::copy(&mut from, &mut to).await;
                });
            }
        });
        port
    }

    /// Asks the bridge for `target`, showing `pass`: the status it answers,
    /// and what comes back of "hello".
    async fn ask(bridge: &Bridge, pass: &str, target: &str) -> (String, String) {
        let at = bridge.url.rsplit_once('@').unwrap().1;
        let mut tcp = TcpStream::connect(at).await.unwrap();
        let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: {pass}\r\n\r\n");
        tcp.write_all(request.as_bytes()).await.unwrap();
        let (head, _) = read_head(&mut tcp).await.unwrap();
        let status = head.start.split(' ').nth(1).unwrap().to_owned();
        if status != "200" {
            return (status, String::new());
        }
        tcp.write_all(b"hello").await.unwrap();
        let mut said = [0; 5];
        tcp.read_exact(&mut said).await.unwrap();
        (status, String::from_utf8(said.to_vec()).unwrap())
    }

    async fn through(lookup: Lookup, host: &str) -> (String, String, Option<Way>) {
        let port = echo().await;
        let bridge = Bridge::start(lookup).await.unwrap();
        let (status, said) = ask(&bridge, &bridge.shared.pass, &format!("{host}:{port}")).await;
        (status, said, bridge.way())
    }

    #[tokio::test]
    async fn with_no_proxy_it_goes_straight_there() {
        let gone = through(Arc::new(|_| Vec::new()), "127.0.0.1").await;
        assert_eq!(gone, ("200".into(), "hello".into(), Some(Way::Direct)));
    }

    #[tokio::test]
    async fn a_proxy_that_is_not_there_is_passed_over() {
        let nowhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let left_over = Proxy { host: "127.0.0.1".into(), port: nowhere };
        let gone = through(Arc::new(move |_| vec![left_over.clone()]), "127.0.0.1").await;
        assert_eq!(gone, ("200".into(), "hello".into(), Some(Way::Direct)));
    }

    #[tokio::test]
    async fn proxies_find_servers_this_computer_cannot() {
        // The name from the root, as iroh writes it.
        let gone = through(FakeProxy::start(Asks::Nothing).lookup(), "relay.corp.invalid.").await;
        assert_eq!(gone, ("200".into(), "hello".into(), Some(Way::Proxied)));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn it_signs_in_with_the_windows_account() {
        for closing in [false, true] {
            let proxy = FakeProxy::start(Asks::Ntlm { closing });
            let gone = through(proxy.lookup(), "relay.corp.invalid").await;
            assert_eq!(gone, ("200".into(), "hello".into(), Some(Way::Proxied)), "closing: {closing}");
        }
    }

    #[tokio::test]
    async fn a_proxy_that_says_no_is_not_gone_around() {
        // The server is right here, and would answer.
        let mut all = vec![(Asks::Forbids, "didn't allow it: 403"), (Asks::Password, "asks for a password")];
        if cfg!(windows) {
            all.push((Asks::NtlmAndRefuses, "didn't take this computer's Windows sign-in"));
        }
        for (asks, why) in all {
            let (status, _, way) = through(FakeProxy::start(asks).lookup(), "127.0.0.1").await;
            assert_eq!(status, "502", "{asks:?}");
            assert!(matches!(&way, Some(Way::Refused(said)) if said.contains(why)), "{asks:?}: {way:?}");
        }
    }

    #[tokio::test]
    async fn no_one_but_iroh_goes_through_it() {
        let port = echo().await;
        let bridge = Bridge::start(Arc::new(|_| panic!("no one may ask"))).await.unwrap();
        for pass in ["", "Basic b3RoZXJkZXNrOg=="] {
            assert_eq!(ask(&bridge, pass, &format!("127.0.0.1:{port}")).await.0, "403");
        }
        assert_eq!(bridge.way(), None);
    }

    #[tokio::test]
    async fn windows_is_asked_once_for_connections_at_once() {
        let asked = Arc::new(AtomicUsize::new(0));
        let counting = asked.clone();
        let port = echo().await;
        let lookup: Lookup = Arc::new(move |url| {
            assert_eq!(url, format!("https://127.0.0.1:{port}/"));
            counting.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            Vec::new()
        });
        let bridge = Bridge::start(lookup).await.unwrap();
        let (pass, target) = (bridge.shared.pass.clone(), format!("127.0.0.1:{port}"));
        tokio::join!(ask(&bridge, &pass, &target), ask(&bridge, &pass, &target), ask(&bridge, &pass, &target));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_end_of_a_chunked_page_is_found() {
        for (page, done) in [
            ("5\r\nsorry\r\n0\r\n\r\n", true),
            ("5;x=y\r\nsorry\r\n0\r\nA: b\r\n\r\n", true),
            ("5\r\nsorry\r\n0\r\n", false),
            ("5\r\nsor", false),
            ("", false),
        ] {
            assert_eq!(chunks_end(page.as_bytes()).unwrap(), done, "{page:?}");
        }
        assert!(chunks_end(b"what\r\n").is_err());
        assert!(chunks_end(b"fffffffffffffff0\r\n").is_err());
    }

    #[test]
    fn offers_are_read_however_they_are_listed() {
        let head = |fields: &[&str]| Head {
            start: "HTTP/1.1 407 X".into(),
            fields: fields.iter().map(|f| ("Proxy-Authenticate".into(), (*f).into())).collect(),
        };
        let both = head(&["Negotiate", "NTLM"]);
        assert_eq!(both.challenge(Scheme::Negotiate), Some(vec![]));
        assert_eq!(both.challenge(Scheme::Ntlm), Some(vec![]));
        assert_eq!(head(&["negotiate, ntlm"]).challenge(Scheme::Ntlm), Some(vec![]));
        assert_eq!(head(&["NTLM aGk="]).challenge(Scheme::Ntlm), Some(b"hi".to_vec()));
        assert_eq!(head(&["Basic realm=\"NTLM\""]).challenge(Scheme::Ntlm), None);
    }
}
