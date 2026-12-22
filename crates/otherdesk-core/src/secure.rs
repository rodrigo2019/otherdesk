//! The encrypted channel between two computers.
//!
//! Each connection runs a Noise XX handshake (the pattern WireGuard's and
//! libp2p's handshakes build on): both sides prove they hold their device key,
//! and everything after it is encrypted and authenticated. Neither side has to
//! know the other's key beforehand; whether to trust it is decided afterwards,
//! by pairing or by finding it among the paired computers.
//!
//! Pairing uses the handshake hash. Both ends of one handshake compute the same
//! hash, while a machine in the middle would run two handshakes with two
//! different hashes, so a 6-digit code drawn from it matches on both screens
//! only when the two computers talk to each other directly.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::identity::{DeviceId, Identity};
use crate::{Error, Result};

pub(crate) const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"otherdesk/1";
/// Noise caps a message at 65535 bytes, 16 of which are the auth tag.
const MAX_NOISE_MESSAGE: usize = 65_535;
const MAX_PLAINTEXT: usize = MAX_NOISE_MESSAGE - 16;

/// The 6-digit code both screens show while pairing, e.g. `482 913`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PairingCode(pub u32);

impl PairingCode {
    fn from_handshake_hash(hash: &[u8]) -> Self {
        let n = u32::from_be_bytes(hash[..4].try_into().expect("hash is at least 4 bytes"));
        PairingCode(n % 1_000_000)
    }
}

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03} {:03}", self.0 / 1000, self.0 % 1000)
    }
}

/// A connection after the handshake, split so one thread can read while
/// others write.
pub struct Channel {
    pub remote: DeviceId,
    pub code: PairingCode,
    pub reader: SecureReader,
    pub writer: SecureWriter,
}

/// Runs the handshake as the side that dialed.
pub fn connect(tcp: TcpStream, me: &Identity) -> Result<Channel> {
    handshake(tcp, me, true, None)
}

/// Runs the handshake as the side that was dialed.
pub fn accept(tcp: TcpStream, me: &Identity) -> Result<Channel> {
    handshake(tcp, me, false, None)
}

/// [`connect`] or [`accept`], where everything read has to arrive by
/// `deadline`, however slowly it trickles in: until
/// [`SecureReader::no_deadline`].
pub(crate) fn set_up(tcp: TcpStream, me: &Identity, dialed: bool, deadline: Instant) -> Result<Channel> {
    handshake(tcp, me, dialed, Some(deadline))
}

fn handshake(mut tcp: TcpStream, me: &Identity, initiator: bool, deadline: Option<Instant>) -> Result<Channel> {
    let builder = snow::Builder::new(NOISE_PARAMS.parse()?).local_private_key(me.private_key())?.prologue(PROLOGUE)?;
    let mut hs = if initiator { builder.build_initiator()? } else { builder.build_responder()? };
    let mut buf = vec![0u8; MAX_NOISE_MESSAGE];
    let mut payload = vec![0u8; MAX_NOISE_MESSAGE];
    // XX is three messages: initiator, responder, initiator.
    for step in 0..3 {
        let ours = (step % 2 == 0) == initiator;
        if ours {
            let n = hs.write_message(&[], &mut buf)?;
            write_chunk(&mut tcp, &buf[..n])?;
        } else {
            let n = read_chunk(&mut tcp, &mut buf, deadline)?;
            hs.read_message(&buf[..n], &mut payload)?;
        }
    }
    let remote =
        hs.get_remote_static().and_then(DeviceId::from_slice).ok_or(Error::Handshake("peer sent no device key"))?;
    if remote == me.id {
        return Err(Error::Handshake("connected to itself"));
    }
    let code = PairingCode::from_handshake_hash(hs.get_handshake_hash());
    let noise = Arc::new(hs.into_stateless_transport_mode()?);
    let reader = SecureReader {
        tcp: tcp.try_clone()?,
        noise: noise.clone(),
        nonce: 0,
        buf: Vec::new(),
        pos: 0,
        cipher: vec![0u8; MAX_NOISE_MESSAGE],
        deadline,
    };
    let writer = SecureWriter { tcp, noise, nonce: 0, buf: Vec::with_capacity(MAX_PLAINTEXT) };
    Ok(Channel { remote, code, reader, writer })
}

fn write_chunk(tcp: &mut TcpStream, bytes: &[u8]) -> io::Result<()> {
    let len = u16::try_from(bytes.len()).expect("noise messages fit in u16");
    let mut frame = Vec::with_capacity(2 + bytes.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(bytes);
    tcp.write_all(&frame)
}

fn read_chunk(tcp: &mut TcpStream, buf: &mut [u8], deadline: Option<Instant>) -> io::Result<usize> {
    let mut len = [0u8; 2];
    read_whole(tcp, &mut len, deadline)?;
    let len = u16::from_be_bytes(len) as usize;
    read_whole(tcp, &mut buf[..len], deadline)?;
    Ok(len)
}

/// Fills `buf`, by `deadline` if there is one. The socket's own timeout
/// alone starts over with every byte that arrives.
fn read_whole(tcp: &mut TcpStream, mut buf: &mut [u8], deadline: Option<Instant>) -> io::Result<()> {
    let Some(deadline) = deadline else { return tcp.read_exact(buf) };
    while !buf.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        tcp.set_read_timeout(Some(left))?;
        match tcp.read(buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn crypto_error(e: snow::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

/// Decrypts the incoming side of a channel into a plain byte stream.
pub struct SecureReader {
    tcp: TcpStream,
    noise: Arc<snow::StatelessTransportState>,
    nonce: u64,
    buf: Vec<u8>,
    pos: usize,
    cipher: Vec<u8>,
    deadline: Option<Instant>,
}

impl SecureReader {
    pub fn tcp(&self) -> &TcpStream {
        &self.tcp
    }

    /// The connection is set up: from now on each read may take `timeout`.
    pub(crate) fn no_deadline(&mut self, timeout: Duration) -> io::Result<()> {
        self.deadline = None;
        self.tcp.set_read_timeout(Some(timeout))
    }
}

impl Read for SecureReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.buf.len() {
            let n = read_chunk(&mut self.tcp, &mut self.cipher, self.deadline)?;
            self.buf.resize(MAX_NOISE_MESSAGE, 0);
            let plain = self.noise.read_message(self.nonce, &self.cipher[..n], &mut self.buf).map_err(crypto_error)?;
            self.nonce += 1;
            self.buf.truncate(plain);
            self.pos = 0;
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Encrypts the outgoing side of a channel. Bytes are sent on `flush` or
/// whenever a full Noise message has built up.
pub struct SecureWriter {
    tcp: TcpStream,
    noise: Arc<snow::StatelessTransportState>,
    nonce: u64,
    buf: Vec<u8>,
}

impl SecureWriter {
    fn send_buffered(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let mut cipher = vec![0u8; MAX_NOISE_MESSAGE];
        let n = self.noise.write_message(self.nonce, &self.buf, &mut cipher).map_err(crypto_error)?;
        self.nonce += 1;
        self.buf.clear();
        write_chunk(&mut self.tcp, &cipher[..n])
    }

    pub(crate) fn tcp(&self) -> &TcpStream {
        &self.tcp
    }

    /// Closes the connection both ways; a thread blocked reading it wakes up.
    pub fn shutdown(&self) {
        let _ = self.tcp.shutdown(std::net::Shutdown::Both);
    }
}

impl Write for SecureWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(MAX_PLAINTEXT - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() == MAX_PLAINTEXT {
            self.send_buffered()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_buffered()?;
        self.tcp.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otherdesk_proto::{ClipboardContent, Message, read_message, write_message};
    use std::net::TcpListener;

    fn identity(name: &str) -> (tempfile::TempDir, Identity) {
        let dir = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create(dir.path(), name.into()).unwrap();
        (dir, id)
    }

    #[test]
    fn both_sides_learn_each_other_and_agree_on_the_code() {
        let (_da, a) = identity("a");
        let (_db, b) = identity("b");
        let (a_id, b_id) = (a.id, b.id);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut ch = accept(tcp, &b).unwrap();
            let got = read_message(&mut ch.reader).unwrap();
            write_message(&mut ch.writer, &got).unwrap();
            (ch.remote, ch.code)
        });
        let mut ch = connect(TcpStream::connect(addr).unwrap(), &a).unwrap();
        // Larger than one Noise message, so it is split and reassembled.
        let big = Message::Clipboard(ClipboardContent::Text("x".repeat(300_000)));
        write_message(&mut ch.writer, &big).unwrap();
        assert_eq!(read_message(&mut ch.reader).unwrap(), big);
        let (server_saw, server_code) = server.join().unwrap();
        assert_eq!(ch.remote, b_id);
        assert_eq!(server_saw, a_id);
        assert_eq!(ch.code, server_code);
    }

    #[test]
    fn a_handshake_that_trickles_in_ends_at_its_deadline() {
        let (_da, a) = identity("a");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut slow = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        std::thread::spawn(move || {
            // One byte at a time, each well within any timeout.
            while slow.write_all(&[0]).is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        // The length of a message that takes minutes to arrive that way.
        let start = Instant::now();
        let mut buf = vec![0u8; MAX_NOISE_MESSAGE];
        let mut reading = tcp.try_clone().unwrap();
        let deadline = start + Duration::from_millis(400);
        assert!(read_whole(&mut reading, &mut buf, Some(deadline)).is_err());
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        assert!(set_up(tcp, &a, false, Instant::now()).is_err());
    }

    #[test]
    fn pairing_codes_are_six_digits() {
        assert_eq!(PairingCode(4_213).to_string(), "004 213");
        assert_eq!(PairingCode::from_handshake_hash(&[0xff; 32]).0, u32::MAX % 1_000_000);
    }
}
