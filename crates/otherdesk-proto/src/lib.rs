//! Wire protocol spoken between Otherdesk peers.
//!
//! Every message travels as one frame: a 4-byte big-endian length followed by
//! that many bytes of JSON. JSON keeps the protocol easy to inspect while it is
//! still changing; the framing lets us swap the encoding later without
//! touching the transport. Frames are written inside the encrypted channel
//! `otherdesk-core` sets up, never in the clear.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

/// Bumped whenever a change makes old and new builds unable to talk.
pub const PROTOCOL_VERSION: u16 = 2;

/// TCP port a peer listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 47_480;

/// Largest frame we accept, so a bad peer cannot make us allocate without bound.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    /// First message each side sends once the channel is encrypted.
    /// `trusted` says whether the sender already has the receiver paired.
    Hello { version: u16, name: String, trusted: bool },
    /// The sender's user confirmed the pairing code.
    PairConfirm,
    /// The sender's user declined the pairing.
    PairReject,
    /// The sender removed the receiver from its paired computers.
    Unpair,
    Ping,
    Pong,
    /// The sender's clipboard changed.
    Clipboard(ClipboardContent),
    /// Input captured on the sender, to be replayed on the receiver.
    Input(InputEvent),
    /// The receiver's desktop was entered (`true`) or left (`false`) on the
    /// sender, so the receiver should start or stop taking remote input.
    Focus(bool),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClipboardContent {
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Relative pointer motion, in pixels.
    MouseMove { dx: i32, dy: i32 },
    MouseButton { button: MouseButton, pressed: bool },
    /// Wheel motion, in notches (120 units per notch on Windows).
    Wheel { dx: i32, dy: i32 },
    /// A key, as a USB HID usage code so it means the same key on every OS.
    Key { usage: u32, pressed: bool },
}

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("connection error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed message: {0}")]
    Malformed(#[from] serde_json::Error),
    #[error("frame of {0} bytes is over the 16 MiB limit")]
    TooLarge(usize),
}

impl ProtoError {
    /// True when the peer closed the connection between two messages.
    pub fn is_disconnect(&self) -> bool {
        matches!(self, ProtoError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
    }
}

pub fn write_message<W: Write + ?Sized>(w: &mut W, msg: &Message) -> Result<(), ProtoError> {
    let body = serde_json::to_vec(msg)?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(ProtoError::TooLarge(body.len()));
    }
    // Fits in u32 because MAX_FRAME_BYTES does.
    let len = body.len() as u32;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(&body)?;
    w.flush()?;
    Ok(())
}

pub fn read_message<R: Read + ?Sized>(r: &mut R) -> Result<Message, ProtoError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(ProtoError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_a_round_trip() {
        let messages = [
            Message::Hello { version: PROTOCOL_VERSION, name: "desk-a".into(), trusted: false },
            Message::PairConfirm,
            Message::Ping,
            Message::Clipboard(ClipboardContent::Text("olá, outro desktop".into())),
            Message::Input(InputEvent::MouseMove { dx: -3, dy: 7 }),
            Message::Input(InputEvent::Key { usage: 0x04, pressed: true }),
            Message::Focus(true),
        ];
        let mut wire = Vec::new();
        for m in &messages {
            write_message(&mut wire, m).unwrap();
        }
        let mut reader = wire.as_slice();
        for m in &messages {
            assert_eq!(&read_message(&mut reader).unwrap(), m);
        }
        assert!(read_message(&mut reader).unwrap_err().is_disconnect());
    }

    #[test]
    fn oversized_frames_are_rejected_before_allocating() {
        let wire = u32::MAX.to_be_bytes();
        let err = read_message(&mut wire.as_slice()).unwrap_err();
        assert!(matches!(err, ProtoError::TooLarge(_)));
    }
}
