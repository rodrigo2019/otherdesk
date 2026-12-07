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
pub const PROTOCOL_VERSION: u16 = 4;

/// TCP port a peer listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 47_480;

/// Largest frame we accept, so a bad peer cannot make us allocate without
/// bound. Big enough for a full-screen screenshot on the clipboard.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    /// First message each side sends once the channel is encrypted.
    /// `trusted` says whether the sender already has the receiver paired;
    /// `port` is where the sender listens, for fetching files from it.
    Hello {
        version: u16,
        name: String,
        trusted: bool,
        port: u16,
    },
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
    /// Instead of `Hello`, on a connection of its own: send file `index` of
    /// the files offered as `offer`, starting at byte `offset`. The answer
    /// is `Hello`, then `FileStart` and the bytes, or `FileError`.
    Fetch {
        offer: u64,
        index: u32,
        offset: u64,
    },
    /// `len` raw bytes of the file follow this frame.
    FileStart {
        len: u64,
    },
    /// The file can't be sent, and why.
    FileError(String),
    /// Input captured on the sender, to be replayed on the receiver.
    Input(InputEvent),
    /// The receiver's desktop was entered (`true`) or left (`false`) on the
    /// sender, so the receiver should start or stop taking remote input.
    Focus(bool),
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum ClipboardContent {
    Text(String),
    /// An image, as a PNG file.
    Image {
        width: u32,
        height: u32,
        #[serde(with = "base64_bytes")]
        png: Vec<u8>,
    },
    /// Files and folders: only their list, the contents are fetched with
    /// [`Message::Fetch`] when someone pastes them.
    Files {
        offer: u64,
        entries: Vec<FileEntry>,
    },
}

/// One file or folder in [`ClipboardContent::Files`]. Folders come before
/// what is in them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Relative path, folders separated by `/`, starting with the name of
    /// what was copied: `Photos/2024/beach.jpg`.
    pub path: String,
    pub dir: bool,
    /// In bytes; 0 for folders.
    pub size: u64,
    /// Last change, in milliseconds since 1970.
    pub modified: Option<u64>,
}

impl std::fmt::Debug for ClipboardContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClipboardContent::Text(t) => write!(f, "Text({} chars)", t.chars().count()),
            ClipboardContent::Image { width, height, png } => {
                write!(f, "Image({width}x{height}, {} bytes)", png.len())
            }
            ClipboardContent::Files { offer, entries } => write!(f, "Files(offer {offer}, {} entries)", entries.len()),
        }
    }
}

/// Bytes as a base64 string: a quarter bigger, where a JSON array of numbers
/// would be three times bigger.
mod base64_bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        STANDARD.decode(text.as_bytes()).map_err(serde::de::Error::custom)
    }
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
    MouseMove {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    /// Wheel motion, in notches (120 units per notch on Windows).
    Wheel {
        dx: i32,
        dy: i32,
    },
    /// A key, as a USB HID usage code so it means the same key on every OS.
    Key {
        usage: u32,
        pressed: bool,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("connection error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed message: {0}")]
    Malformed(#[from] serde_json::Error),
    #[error("frame of {0} bytes is over the 64 MiB limit")]
    TooLarge(usize),
}

impl ProtoError {
    /// True when the peer closed the connection between two messages.
    pub fn is_disconnect(&self) -> bool {
        matches!(self, ProtoError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
    }
}

pub fn write_message<W: Write + ?Sized>(w: &mut W, msg: &Message) -> Result<(), ProtoError> {
    write_frame(w, &encode_frame(msg)?)
}

/// Encodes a message as a whole frame, to send it to several peers without
/// encoding it again, or to learn it is too large before sending anything.
pub fn encode_frame(msg: &Message) -> Result<Vec<u8>, ProtoError> {
    let mut frame = vec![0u8; 4];
    serde_json::to_writer(&mut frame, msg)?;
    let len = frame.len() - 4;
    if len > MAX_FRAME_BYTES {
        return Err(ProtoError::TooLarge(len));
    }
    // Fits in u32 because MAX_FRAME_BYTES does.
    frame[..4].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(frame)
}

/// Sends a frame from [`encode_frame`].
pub fn write_frame<W: Write + ?Sized>(w: &mut W, frame: &[u8]) -> Result<(), ProtoError> {
    w.write_all(frame)?;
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
            Message::Hello { version: PROTOCOL_VERSION, name: "desk-a".into(), trusted: false, port: 47_480 },
            Message::PairConfirm,
            Message::Ping,
            Message::Clipboard(ClipboardContent::Text("olá, outro desktop".into())),
            Message::Clipboard(ClipboardContent::Image { width: 2, height: 1, png: vec![0, 1, 2, 254, 255] }),
            Message::Clipboard(ClipboardContent::Files {
                offer: 7,
                entries: vec![
                    FileEntry { path: "Fotos".into(), dir: true, size: 0, modified: None },
                    FileEntry { path: "Fotos/praia.jpg".into(), dir: false, size: 40 << 30, modified: Some(1) },
                ],
            }),
            Message::Fetch { offer: 7, index: 1, offset: 1 << 33 },
            Message::FileStart { len: 40 << 30 },
            Message::FileError("gone".into()),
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
