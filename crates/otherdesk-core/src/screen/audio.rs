//! A second ordered stream keeps Opus out from behind large video packets.
//! An older peer, a failed dial or a failed write keeps the inline path.
use super::*;
use std::sync::atomic::AtomicU64;

#[derive(Default)]
struct Player {
    enabled: bool,
    unavailable: bool,
    separate: bool,
    speakers: Option<(Box<dyn SoundPlayer>, SoundDecoder)>,
    socket: Option<TcpStream>,
}

impl Player {
    fn play(&mut self, screens: &dyn Screens, packet: &[u8]) {
        if !self.enabled || self.unavailable {
            return;
        }
        if self.speakers.is_none() {
            match screens.speakers().and_then(|s| Ok((s, SoundDecoder::new()?))) {
                Ok(pair) => self.speakers = Some(pair),
                Err(e) => {
                    eprintln!("otherdesk: can't play remote sound: {e}");
                    self.unavailable = true;
                    return;
                }
            }
        }
        if let Some((player, decoder)) = &mut self.speakers
            && let Ok(samples) = decoder.decode(packet)
        {
            player.play(samples);
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Default)]
pub(super) struct Playback {
    player: Arc<Mutex<Player>>,
    bytes: Arc<AtomicU64>,
}

impl Playback {
    pub(super) fn set_shared(&self, shared: bool, listening: bool) {
        let mut player = self.player.lock().unwrap_or_else(|e| e.into_inner());
        // The audio reader checks hearing.on() on every packet, so a
        // re-enabled stream doesn't have to wait for the next video.
        player.enabled = shared;
        if !shared || !listening {
            player.speakers = None;
        }
    }

    pub(super) fn inline(&self, screens: &dyn Screens, packet: &[u8]) {
        let mut player = self.player.lock().unwrap_or_else(|e| e.into_inner());
        // Packets queued behind the last large picture may arrive after
        // the dedicated stream has already started playing newer audio.
        if !player.separate {
            player.play(screens, packet);
        }
    }

    pub(super) fn take_bytes(&self) -> usize {
        self.bytes.swap(0, Ordering::Relaxed) as usize
    }

    pub(super) fn connect(
        &self,
        inner: &Arc<Inner>,
        peer: DeviceId,
        route: Route,
        target: Target,
        serial: u64,
        hearing: &Arc<Hearing>,
    ) {
        let (weak, bytes) = (Arc::downgrade(&self.player), self.bytes.clone());
        let (inner, hearing) = (inner.clone(), hearing.clone());
        spawn("otherdesk-audio-in", move || {
            let Some(screens) = inner.screens.clone() else { return };
            let Ok(mut ch) = open(&inner, peer, route, target, serial) else { return };
            drop(inner);
            let Some(player) = weak.upgrade() else { return };
            let Ok(socket) = ch.reader.tcp().try_clone() else { return };
            player.lock().unwrap_or_else(|e| e.into_inner()).socket = Some(socket);
            drop(player);
            // Only a weak reference across a blocking read: dropping the
            // video session also interrupts this connection during silence.
            while let Ok(ScreenUpdate::Audio(packet)) = read_update(&mut ch.reader) {
                let Some(player) = weak.upgrade() else { return };
                bytes.fetch_add(packet.len() as u64, Ordering::Relaxed);
                let mut p = player.lock().unwrap_or_else(|e| e.into_inner());
                p.separate = true;
                if hearing.on() {
                    p.play(&*screens, &packet);
                }
            }
            ch.writer.shutdown();
            if let Some(player) = weak.upgrade() {
                let mut p = player.lock().unwrap_or_else(|e| e.into_inner());
                p.socket = None;
                p.separate = false;
            }
        });
    }
}

fn open(inner: &Inner, peer: DeviceId, route: Route, target: Target, serial: u64) -> crate::Result<Channel> {
    let tcp = inner.open(peer, route, target, CONNECT_TIMEOUT)?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut ch = secure::connect(tcp, &inner.me)?;
    if ch.remote != peer {
        return Err(crate::Error::Protocol);
    }
    write_message(&mut ch.writer, &Message::Listen(serial))?;
    if !matches!(read_message(&mut ch.reader)?, Message::Hello { version: PROTOCOL_VERSION, trusted: true, .. }) {
        return Err(crate::Error::Protocol);
    }
    ch.reader.tcp().set_read_timeout(None)?;
    Ok(ch)
}
