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
pub const PROTOCOL_VERSION: u16 = 17;

/// TCP port a peer listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 47_480;

/// TCP port of the screen host: the copy a Windows service keeps running on
/// the computer's console, which shows the screen even locked or with nobody
/// signed in. It answers only `Watch`; watchers try it first.
pub const SCREEN_PORT: u16 = 47_481;

/// Largest frame we accept, so a bad peer cannot make us allocate without
/// bound. Big enough for a full-screen screenshot on the clipboard.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Largest frame accepted from a computer before it is known to be paired:
/// what is said until then is short.
pub const MAX_STRANGER_FRAME_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    /// First message each side sends once the channel is encrypted.
    /// `trusted` says whether the sender already has the receiver paired;
    /// `port` is where the sender listens, for fetching files from it.
    ///
    /// Its fields stay as they are, whatever the protocol version: it is
    /// how two computers on different versions tell each other so, and
    /// learn which Otherdesk to [`Message::Update`] to.
    Hello {
        version: u16,
        name: String,
        trusted: bool,
        port: u16,
        /// The sender's Otherdesk version, like "0.2.0". Older senders
        /// leave it out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app: Option<String>,
    },
    /// After `Hello`, when the two aren't both paired already, from the side
    /// that was dialed: a hash that settles which `PairNonce` it will send,
    /// before it sees the other's. The pairing code comes out of both.
    PairCommit([u8; 32]),
    /// A random number for the pairing code: first from the side that dialed,
    /// once it has the `PairCommit`; then from the side that was dialed.
    /// Nothing else is said until then, and there is no code to confirm.
    PairNonce([u8; 32]),
    /// In place of `PairCommit`: not now, as too many pairings with the
    /// sender were begun and not confirmed. Worth trying again in `seconds`.
    PairLater {
        seconds: u32,
    },
    /// The sender's user confirmed the pairing code.
    PairConfirm,
    /// The sender's user declined the pairing.
    PairReject,
    /// The sender removed the receiver from its paired computers.
    Unpair,
    /// Answered with `Pong` at once: how long that takes is how long the
    /// connection takes there and back. On a screen stream (from the
    /// computer watching), answered with [`ScreenUpdate::Pong`] instead;
    /// older screens' sides don't answer it there.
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
    /// Instead of `Hello`, on a connection of its own: show me your screen.
    /// The answer is `Hello`, then `ScreenStart` and a stream of
    /// [`ScreenUpdate`]s until the connection closes, or `ScreenError`.
    /// `width` by `height` is the most the watcher shows (its screen, in
    /// pixels): bigger pictures are made smaller before they are sent.
    Watch {
        width: u16,
        height: u16,
        /// How good the picture should be, against how much it sends.
        quality: StreamQuality,
        /// Pictures the screen's side may send before the watcher has
        /// shown the first: 1 shows each one soonest, more keep motion
        /// smoother when the network or the decoder is slow.
        in_flight: u8,
        /// The video the watcher can decode.
        codecs: Vec<VideoCodec>,
        /// Switch the monitor shown to the display mode that suits
        /// `width` by `height` best while it is watched, so each pixel sent
        /// is one pixel there. Older watchers leave it out: false.
        #[serde(default)]
        match_screen: bool,
        /// The watcher can play sound: `Some(true)` asks for the screen's
        /// side's sound now, `Some(false)` not yet (see [`Message::Sound`]).
        /// Older watchers leave it out, and are never sent sound.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sound: Option<bool>,
        /// The watcher wants to know where each monitor is on the desktop
        /// ([`Monitor::place`]), to carry a drag from one to the next.
        /// Older watchers leave it out, and are sent monitors without.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        places: bool,
        /// Some asks for the feedback protocol (ScreenReady, FrameDone,
        /// Visible and a separate sound connection). Old hosts ignore it
        /// and reply ScreenStart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adaptive: Option<Adaptive>,
        /// Required since protocol 16. Accept the old shape only to return
        /// a clear refusal before opening capture.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tuning: Option<StreamTuning>,
    },
    /// The screen stream starts after this frame.
    ScreenStart,
    /// Like ScreenStart, allowing feedback and a sound channel for this session.
    ScreenReady(u64),
    /// Opens sound for the same authenticated peer and screen session.
    Listen(u64),
    /// One credit returned after decoding. Busy means the display fell behind.
    FrameDone {
        decode_us: u32,
        busy: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<FrameFeedback>,
    },
    /// A hidden desktop keeps its connection warm at a lower cadence.
    Visible(bool),
    /// The screen can't be shown, and why.
    ScreenError(String),
    /// From the computer watching: the next picture should decode on its
    /// own (the decoder lost track).
    Keyframe,
    /// From the computer watching: one more picture arrived and was
    /// decoded. The screen's side keeps only a few pictures unanswered, so
    /// a slow network or decoder drops pictures rather than lagging behind.
    Shown,
    /// From the computer watching: show this monitor (an index into the
    /// last [`ScreenUpdate::Monitors`]).
    ShowMonitor(u8),
    /// The receiver may now (`true`) or may no longer (`false`) open the
    /// sender's drives. Sent once a paired connection is up, and again when
    /// that setting changes.
    Drives(bool),
    /// Instead of `Hello`, on a connection of its own: let me use your
    /// drives. The answer is `Hello`, then `DrivesStart` and a [`FsReply`]
    /// to each [`FsRequest`] until the connection closes, or `DrivesError`.
    OpenDrives,
    /// Requests can be sent after this frame.
    DrivesStart,
    /// The drives can't be opened, and why.
    DrivesError(String),
    /// From the computer watching: send small pictures of every monitor,
    /// each fitting in `width` by `height` pixels, now and whenever they
    /// change ([`ScreenUpdate::Thumbnail`]); `None` stops them. Asked for
    /// only while the person looks at the monitors to pick one.
    Thumbnails(Option<(u16, u16)>),
    /// The sender's network adapters' hardware addresses, so the receiver
    /// can wake it up (Wake-on-LAN) once it is asleep or off. Sent once a
    /// paired connection is up.
    Macs(Vec<[u8; 6]>),
    /// How to reach the sender over the internet: its iroh key (64 hex
    /// digits) and relay server (`None` when it uses servers that look keys
    /// up). Sent once a paired connection is up, whether or not its internet
    /// is on, so two computers that turn it on after they part still find
    /// each other, and again when its servers change. `None` forgets it:
    /// 0.3.0 and older send that when their internet is turned off.
    Internet(Option<InternetAddr>),
    /// Instead of `Hello`, on a connection of its own, from a paired
    /// computer: update yourself to the newest Otherdesk release. The
    /// answer is `Hello`, then `Updating`.
    ///
    /// It and `Updating` never change: they are how a computer gets
    /// another one, running a version it can't otherwise talk to, onto
    /// the same version.
    Update,
    /// What the computer asked to `Update` does about it.
    Updating(UpdateReply),
    /// From the computer watching: send this screen's sound (`true`) or
    /// stop (`false`). Sent only to a screen's side that offered its sound
    /// with [`ScreenUpdate::Sound`]: older ones don't know it.
    Sound(bool),
}

/// The answer to [`Message::Update`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateReply {
    /// Updating from `from` to `to`: it goes away for a minute or two
    /// while setup replaces it, and comes back on `to`.
    Started { from: String, to: String },
    /// It already runs the newest release, `version`.
    UpToDate { version: String },
    /// It won't or can't update, and why.
    Refused(String),
}

/// Where a computer can be reached over the internet ([`Message::Internet`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternetAddr {
    pub key: String,
    pub relay: Option<String>,
}

/// Which controls the sender can change during a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Adaptive {
    #[default]
    Off,
    /// Adjust pacing and the queue, keeping Best's quantizer.
    Detail,
    /// Also allow coarser motion when the network falls behind.
    Motion,
}

/// Video policy only. Capturing game input is a separate local choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum StreamProfile {
    #[default]
    Automatic,
    Productivity,
    Smooth,
    Gaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FrameRate {
    #[default]
    Auto,
    Fps30,
    Fps60,
    Fps90,
    Fps120,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Chroma {
    #[default]
    Auto,
    Full,
    Subsampled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Acceleration {
    #[default]
    Auto,
    Disabled,
}

/// What actually processes the picture, including both streams for 4:4:4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Engine {
    #[default]
    Unknown,
    Hardware,
    Software,
    Mixed,
}

/// What a computer's own monitors do while it shows on a virtual display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OwnMonitors {
    /// Nothing changes on them, the main one included: the virtual display
    /// is one more.
    Unchanged,
    /// They stay on, but the virtual display is the main one, with the
    /// taskbar and new windows.
    #[default]
    Secondary,
    /// They turn off: everything is on the virtual display.
    Off,
}

impl OwnMonitors {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamTuning {
    pub profile: StreamProfile,
    pub fps: FrameRate,
    pub chroma: Chroma,
    pub acceleration: Acceleration,
    pub preferred: Option<VideoCodec>,
    pub refresh_hz: Option<u32>,
    /// Show the computer on a virtual display of the watcher's size and
    /// `refresh_hz`. A computer that can't, or an older one, goes by
    /// `match_screen`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub virtual_display: bool,
    /// With `virtual_display`.
    #[serde(skip_serializing_if = "OwnMonitors::is_default")]
    pub own_monitors: OwnMonitors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FrameFeedback {
    pub format: VideoFormat,
    pub decoder: Engine,
    pub failed: bool,
    /// A CPU reference is available for lossless scroll copies.
    pub scroll_base: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fallback {
    Codec,
    Chroma,
    Mixed,
    Encoder,
    Decoder,
    Throughput,
    Lossless,
    /// The virtual display asked for needs its driver and the Otherdesk
    /// service there. Like the next one, told only to who asked for it.
    NoVirtualDisplay,
    /// It couldn't be turned on.
    VirtualDisplay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamLimit {
    Refresh,
    Engine,
    Hidden,
    Encoder,
    Decoder,
    Display,
    Network,
}

/// Sender observations over one sampling window, in microseconds. No
/// clocks, desktop content, error strings or input events cross this way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamReport {
    pub encoder: Engine,
    /// Nominal rate used for codec timestamps, independent of pacing.
    pub codec_fps: Option<u32>,
    pub target_fps: Option<u32>,
    pub in_flight: u8,
    pub capture_p95: Option<u32>,
    pub source_interval_p95: Option<u32>,
    pub conversion_p95: Option<u32>,
    pub encode_p95: Option<u32>,
    pub send_p95: Option<u32>,
    pub input_p95: Option<u32>,
    pub fallback: Option<Fallback>,
    pub limited_by: Option<StreamLimit>,
}

/// How a screen is streamed: a choice of the computer watching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum StreamQuality {
    /// As sharp as the screen itself, for a wired local network: every
    /// pixel's own color (4:4:4), fine quantization, 60 pictures a second,
    /// no bitrate limit (about 50 Mbit/s while text scrolls).
    #[default]
    Max,
    /// Still 4:4:4 and 60 pictures a second, coarser while things move
    /// (about 20 Mbit/s while text scrolls).
    Balanced,
    /// For slow or far networks (a VPN, the internet): 30 pictures a
    /// second and coarser still (a few Mbit/s while text scrolls).
    Saver,
    /// Every pixel exactly as on the other screen, moving or still, for a
    /// gigabit network: hundreds of Mbit/s while a whole screen scrolls.
    /// Falls back to [`StreamQuality::Max`] where it can't be had.
    Lossless,
}

/// A video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
    /// Every pixel exactly as it is: the parts of the screen that changed,
    /// compressed without loss.
    Lossless,
}

impl VideoCodec {
    fn code(self) -> u8 {
        match self {
            VideoCodec::H264 => 1,
            VideoCodec::Hevc => 2,
            VideoCodec::Av1 => 3,
            VideoCodec::Lossless => 4,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => VideoCodec::H264,
            2 => VideoCodec::Hevc,
            3 => VideoCodec::Av1,
            4 => VideoCodec::Lossless,
            _ => return None,
        })
    }
}

/// How a picture of a screen stream is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VideoFormat {
    pub codec: VideoCodec,
    /// Every pixel keeps its own color (4:4:4): the data is two pictures
    /// of the same size, a 4-byte big-endian length then the first, then
    /// the second, which holds the color the first leaves out.
    pub full_chroma: bool,
}

impl Default for VideoFormat {
    fn default() -> Self {
        VideoFormat { codec: VideoCodec::H264, full_chroma: false }
    }
}

/// One request on a drives connection. Requests may be answered out of
/// order: the reply carries the same `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FsRequest {
    pub id: u64,
    pub op: FsOp,
}

/// What a drives connection can ask. Paths are relative to the other
/// computer's top level, folders separated by `/`: its top level lists one
/// folder per drive (`C`, `D`), so `C/Users/ana/notes.txt` is
/// `C:\Users\ana\notes.txt` on Windows. The empty path is the top level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FsOp {
    /// Keeps the connection open while nothing else is asked.
    Ping,
    /// What is at `path`.
    Stat { path: String },
    /// What is in the folder at `path`.
    List { path: String },
    /// Opens the file at `path` for reading, and for writing too when
    /// `write`. With `create` it is made first, and fails if it exists.
    /// Answered with [`FsOk::Opened`].
    Open { path: String, write: bool, create: bool },
    /// Makes the folder `path`; fails if something is there.
    MakeDir { path: String },
    /// Up to `len` bytes of an open file from `offset`. Answered with
    /// [`FsOk::Data`], fewer bytes (or none) at the end of the file.
    Read { handle: u64, offset: u64, len: u32 },
    /// `len` bytes follow this request, to write at `offset`, or at the end
    /// of the file when `None`. With `within`, only what fits in the file's
    /// size now is written (the rest is dropped). Answered with
    /// [`FsOk::Written`].
    Write { handle: u64, offset: Option<u64>, len: u32, within: bool },
    /// Makes an open file `size` bytes long.
    SetSize { handle: u64, size: u64 },
    /// Changes what is given; `None` keeps it. Times as in [`FsInfo`].
    SetInfo {
        path: String,
        attributes: Option<u32>,
        created: Option<u64>,
        accessed: Option<u64>,
        modified: Option<u64>,
    },
    /// Writes what an open file holds in memory to disk.
    Flush { handle: u64 },
    /// Done with an open file.
    Close { handle: u64 },
    /// Removes the file, or the empty folder when `dir`.
    Delete { path: String, dir: bool },
    /// Moves or renames; replaces a file at `to` only when `replace`.
    Rename { from: String, to: String, replace: bool },
    /// Size and free space of the drives, together.
    Space,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FsReply {
    pub id: u64,
    pub result: Result<FsOk, FsError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FsOk {
    Done,
    Info(FsInfo),
    List(Vec<FsInfo>),
    Opened {
        handle: u64,
        info: FsInfo,
    },
    /// `len` bytes follow this reply.
    Data {
        len: u32,
    },
    /// How many bytes were written, and the file afterwards.
    Written {
        len: u32,
        info: FsInfo,
    },
    Space {
        total: u64,
        free: u64,
    },
}

/// A file or folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsInfo {
    /// Its name in its folder; empty for the top level.
    pub name: String,
    pub dir: bool,
    /// In bytes; 0 for folders.
    pub size: u64,
    /// Windows' `FILE_ATTRIBUTE_*` bits (read-only, hidden, system,
    /// archive…).
    pub attributes: u32,
    /// Times in 100-nanosecond steps since 1601 (Windows' `FILETIME`); 0
    /// when unknown.
    pub created: u64,
    pub accessed: u64,
    pub modified: u64,
    /// A drive's own name (its volume label, like `OS`), for the folders of
    /// the top level only; `None` everywhere else, and from computers that
    /// don't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum FsError {
    #[error("not found")]
    NotFound,
    #[error("already exists")]
    Exists,
    #[error("access denied")]
    Denied,
    #[error("the folder isn't empty")]
    NotEmpty,
    #[error("in use by another program")]
    InUse,
    #[error("not a folder")]
    NotADirectory,
    #[error("a folder, not a file")]
    IsADirectory,
    #[error("the disk is full")]
    Full,
    #[error("{0}")]
    Other(String),
}

/// Sends a request, and the bytes of a [`FsOp::Write`] right after it.
pub fn write_fs_request<W: Write + ?Sized>(w: &mut W, request: &FsRequest, data: &[u8]) -> Result<(), ProtoError> {
    write_json(w, request)?;
    w.write_all(data)?;
    w.flush()?;
    Ok(())
}

/// Reads a request, and the bytes of a [`FsOp::Write`].
pub fn read_fs_request<R: Read + ?Sized>(r: &mut R) -> Result<(FsRequest, Vec<u8>), ProtoError> {
    let request: FsRequest = read_json(r)?;
    let data = match request.op {
        FsOp::Write { len, .. } => read_bytes(r, len)?,
        _ => Vec::new(),
    };
    Ok((request, data))
}

/// Sends a reply, and the bytes of a [`FsOk::Data`] right after it.
pub fn write_fs_reply<W: Write + ?Sized>(w: &mut W, reply: &FsReply, data: &[u8]) -> Result<(), ProtoError> {
    write_json(w, reply)?;
    w.write_all(data)?;
    w.flush()?;
    Ok(())
}

/// Reads a reply, and the bytes of a [`FsOk::Data`].
pub fn read_fs_reply<R: Read + ?Sized>(r: &mut R) -> Result<(FsReply, Vec<u8>), ProtoError> {
    let reply: FsReply = read_json(r)?;
    let data = match reply.result {
        Ok(FsOk::Data { len }) => read_bytes(r, len)?,
        _ => Vec::new(),
    };
    Ok((reply, data))
}

fn write_json<W: Write + ?Sized, T: Serialize>(w: &mut W, value: &T) -> Result<(), ProtoError> {
    let mut frame = vec![0u8; 4];
    serde_json::to_writer(&mut frame, value)?;
    let len = frame.len() - 4;
    if len > MAX_FRAME_BYTES {
        return Err(ProtoError::TooLarge(len));
    }
    frame[..4].copy_from_slice(&(len as u32).to_be_bytes());
    w.write_all(&frame)?;
    Ok(())
}

fn read_json<R: Read + ?Sized, T: serde::de::DeserializeOwned>(r: &mut R) -> Result<T, ProtoError> {
    read_json_within(r, || MAX_FRAME_BYTES)
}

fn read_json_within<R: Read + ?Sized, T: serde::de::DeserializeOwned>(
    r: &mut R,
    most: impl FnOnce() -> usize,
) -> Result<T, ProtoError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > most() {
        return Err(ProtoError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn read_bytes<R: Read + ?Sized>(r: &mut R, len: u32) -> Result<Vec<u8>, ProtoError> {
    let len = len as usize;
    if len > MAX_FRAME_BYTES {
        return Err(ProtoError::TooLarge(len));
    }
    let mut data = vec![0u8; len];
    r.read_exact(&mut data)?;
    Ok(data)
}

/// One item of a screen stream: binary, not JSON, since it is most of what
/// goes over the network while someone watches.
#[derive(Debug, Clone, PartialEq)]
pub enum ScreenUpdate {
    /// Compressed video (H.264 and HEVC in Annex B, AV1 as OBUs) for a
    /// `width` by `height` picture; `keyframe` when it decodes without the
    /// pictures before it.
    Video { width: u16, height: u16, keyframe: bool, format: VideoFormat, data: Vec<u8> },
    /// Vertical copy spans and new pixels relative to the previous picture.
    /// Only in an adaptive session, with the same credit as a video packet.
    Scroll(Vec<u8>),
    /// Only for watchers which explicitly sent `Watch::tuning`.
    Report(StreamReport),
    /// Why there is no picture for now ("the screen is locked"); empty when
    /// pictures resume.
    Status(String),
    /// Nothing new: sent now and then so a quiet screen still shows the
    /// connection is alive.
    Idle,
    /// The pointer the watcher shows over the picture, standing in for the
    /// real one so it moves without the video's delay; `None` when the
    /// real one is in the picture (someone there moves it, or it has a
    /// shape of the program's own) or hidden.
    Pointer(Option<PointerShape>),
    /// The monitors there are, left to right, and which one is showing.
    /// Their places go only to watchers that asked (`Watch { places }`):
    /// older ones can't read them.
    Monitors { showing: u8, monitors: Vec<Monitor> },
    /// A small picture of monitor `monitor` (an index into the last
    /// [`ScreenUpdate::Monitors`]), as a PNG file.
    Thumbnail { monitor: u8, png: Vec<u8> },
    /// The shortcuts the screen's side can do for the watcher (see
    /// [`InputEvent::Shortcut`]): sent once, before the first picture.
    Shortcuts(Vec<Shortcut>),
    /// Whether the screen's side shares its sound: sent only to watchers
    /// that said they can play it (`Watch { sound: Some(_) }`), once before
    /// the first picture and again when it changes.
    Sound { shared: bool },
    /// 10 ms of the screen's side's sound, as one Opus packet (48 kHz,
    /// stereo). Sent only while the watcher asks for it, and nothing at
    /// all while nothing plays.
    Audio(Vec<u8>),
    /// The answer to a [`Message::Ping`] the watcher sent on the stream:
    /// it comes after the pictures sent before it, so the time it takes
    /// is the delay the stream adds, the network's and its queue's. Sent
    /// only to watchers that ping.
    Pong,
}

/// One of a computer's monitors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Monitor {
    pub width: u16,
    pub height: u16,
    /// The main one, where the taskbar's clock is.
    pub primary: bool,
    /// Where its top left corner is on the desktop, in pixels (the main
    /// monitor's is 0, 0): which monitors touch, and where. `None` from
    /// computers that don't say.
    pub place: Option<(i32, i32)>,
}

impl Monitor {
    /// The monitor that touches `monitors[from]` on `side` at `along` (a
    /// point of that edge, in desktop pixels: a row for the left and right
    /// sides, a column for the top and bottom), as the pointer passes from
    /// one monitor to another there; `None` where no monitor does, or
    /// places are unknown.
    pub fn beside(monitors: &[Monitor], from: usize, side: Side, along: i32) -> Option<usize> {
        let a = monitors.get(from)?;
        let (ax, ay) = a.place?;
        let (aw, ah) = (i32::from(a.width), i32::from(a.height));
        monitors.iter().enumerate().find_map(|(i, b)| {
            let (bx, by) = b.place?;
            let (bw, bh) = (i32::from(b.width), i32::from(b.height));
            let touches = match side {
                Side::Left => bx + bw == ax && (by..by + bh).contains(&along),
                Side::Right => bx == ax + aw && (by..by + bh).contains(&along),
                Side::Top => by + bh == ay && (bx..bx + bw).contains(&along),
                Side::Bottom => by == ay + ah && (bx..bx + bw).contains(&along),
            };
            (i != from && touches).then_some(i)
        })
    }
}

/// A side of a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

/// The standard pointer shapes, as every system has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerShape {
    Arrow,
    Text,
    Hand,
    Wait,
    /// An arrow with a small hourglass: busy, but still usable.
    Busy,
    Cross,
    ResizeUpDown,
    ResizeLeftRight,
    /// Top-left to bottom-right.
    ResizeDiagonal,
    /// Top-right to bottom-left.
    ResizeOtherDiagonal,
    Move,
    NotAllowed,
    Help,
}

impl PointerShape {
    const ALL: [PointerShape; 13] = [
        PointerShape::Arrow,
        PointerShape::Text,
        PointerShape::Hand,
        PointerShape::Wait,
        PointerShape::Busy,
        PointerShape::Cross,
        PointerShape::ResizeUpDown,
        PointerShape::ResizeLeftRight,
        PointerShape::ResizeDiagonal,
        PointerShape::ResizeOtherDiagonal,
        PointerShape::Move,
        PointerShape::NotAllowed,
        PointerShape::Help,
    ];

    fn code(self) -> u8 {
        Self::ALL.iter().position(|s| *s == self).expect("listed") as u8 + 1
    }

    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code).checked_sub(1)?).copied()
    }
}

const UPDATE_VIDEO: u8 = 1;
const UPDATE_KEYFRAME: u8 = 2;
const UPDATE_STATUS: u8 = 3;
const UPDATE_IDLE: u8 = 4;
const UPDATE_POINTER: u8 = 5;
const UPDATE_MONITORS: u8 = 6;
const UPDATE_THUMBNAIL: u8 = 7;
const UPDATE_SHORTCUTS: u8 = 8;
const UPDATE_SOUND: u8 = 9;
const UPDATE_AUDIO: u8 = 10;
const UPDATE_PONG: u8 = 11;
/// [`ScreenUpdate::Monitors`] with their places, each monitor 13 bytes.
const UPDATE_PLACED_MONITORS: u8 = 12;
const UPDATE_SCROLL: u8 = 13;
const UPDATE_REPORT: u8 = 14;

/// Writes a [`ScreenUpdate`]: a 4-byte length, a kind byte, then for video
/// a 2-byte width and height, a format byte (the codec, plus 0x80 for full
/// color) and the data, for status UTF-8 text, for audio the Opus packet.
pub fn write_update<W: Write + ?Sized>(w: &mut W, update: &ScreenUpdate) -> Result<(), ProtoError> {
    let mut head = Vec::with_capacity(9);
    let list;
    let body: &[u8] = match update {
        ScreenUpdate::Report(report) => {
            head.push(UPDATE_REPORT);
            list = serde_json::to_vec(report)?;
            &list
        }
        ScreenUpdate::Monitors { showing, monitors } => {
            let count = u8::try_from(monitors.len()).map_err(|_| ProtoError::TooLarge(monitors.len()))?;
            // With places only when every monitor has one.
            let placed = !monitors.is_empty() && monitors.iter().all(|m| m.place.is_some());
            head.extend([if placed { UPDATE_PLACED_MONITORS } else { UPDATE_MONITORS }, *showing, count]);
            list = monitors
                .iter()
                .flat_map(|m| {
                    let mut b = Vec::with_capacity(13);
                    b.extend_from_slice(&m.width.to_be_bytes());
                    b.extend_from_slice(&m.height.to_be_bytes());
                    b.push(u8::from(m.primary));
                    if let (true, Some((x, y))) = (placed, m.place) {
                        b.extend_from_slice(&x.to_be_bytes());
                        b.extend_from_slice(&y.to_be_bytes());
                    }
                    b
                })
                .collect::<Vec<u8>>();
            &list
        }
        ScreenUpdate::Video { width, height, keyframe, format, data } => {
            head.push(if *keyframe { UPDATE_KEYFRAME } else { UPDATE_VIDEO });
            head.extend_from_slice(&width.to_be_bytes());
            head.extend_from_slice(&height.to_be_bytes());
            head.push(format.codec.code() | if format.full_chroma { 0x80 } else { 0 });
            data
        }
        ScreenUpdate::Status(text) => {
            head.push(UPDATE_STATUS);
            text.as_bytes()
        }
        ScreenUpdate::Idle => {
            head.push(UPDATE_IDLE);
            &[]
        }
        ScreenUpdate::Pointer(shape) => {
            head.extend([UPDATE_POINTER, shape.map_or(0, PointerShape::code)]);
            &[]
        }
        ScreenUpdate::Thumbnail { monitor, png } => {
            head.extend([UPDATE_THUMBNAIL, *monitor]);
            png
        }
        ScreenUpdate::Shortcuts(shortcuts) => {
            head.push(UPDATE_SHORTCUTS);
            list = shortcuts.iter().map(|s| s.code()).collect::<Vec<u8>>();
            &list
        }
        ScreenUpdate::Sound { shared } => {
            head.extend([UPDATE_SOUND, u8::from(*shared)]);
            &[]
        }
        ScreenUpdate::Audio(packet) => {
            head.push(UPDATE_AUDIO);
            packet
        }
        ScreenUpdate::Scroll(packet) => {
            head.push(UPDATE_SCROLL);
            packet
        }
        ScreenUpdate::Pong => {
            head.push(UPDATE_PONG);
            &[]
        }
    };
    let len = head.len() + body.len();
    if len > MAX_FRAME_BYTES {
        return Err(ProtoError::TooLarge(len));
    }
    w.write_all(&(len as u32).to_be_bytes())?;
    w.write_all(&head)?;
    w.write_all(body)?;
    w.flush()?;
    Ok(())
}

pub fn read_update<R: Read + ?Sized>(r: &mut R) -> Result<ScreenUpdate, ProtoError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(ProtoError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let bad = || ProtoError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed screen update"));
    match body.first().copied() {
        Some(kind @ (UPDATE_VIDEO | UPDATE_KEYFRAME)) if body.len() >= 6 => Ok(ScreenUpdate::Video {
            width: u16::from_be_bytes([body[1], body[2]]),
            height: u16::from_be_bytes([body[3], body[4]]),
            keyframe: kind == UPDATE_KEYFRAME,
            format: VideoFormat {
                codec: VideoCodec::from_code(body[5] & 0x7F).ok_or_else(bad)?,
                full_chroma: body[5] & 0x80 != 0,
            },
            data: body.split_off(6),
        }),
        Some(UPDATE_STATUS) => String::from_utf8(body.split_off(1)).map(ScreenUpdate::Status).map_err(|_| bad()),
        Some(UPDATE_IDLE) => Ok(ScreenUpdate::Idle),
        Some(kind @ (UPDATE_MONITORS | UPDATE_PLACED_MONITORS))
            if body.len() >= 3 && {
                let each = if kind == UPDATE_PLACED_MONITORS { 13 } else { 5 };
                body.len() == 3 + usize::from(body[2]) * each
            } =>
        {
            let each = if kind == UPDATE_PLACED_MONITORS { 13 } else { 5 };
            let monitors = body[3..]
                .chunks_exact(each)
                .map(|m| Monitor {
                    width: u16::from_be_bytes([m[0], m[1]]),
                    height: u16::from_be_bytes([m[2], m[3]]),
                    primary: m[4] != 0,
                    place: (each == 13).then(|| {
                        (i32::from_be_bytes([m[5], m[6], m[7], m[8]]), i32::from_be_bytes([m[9], m[10], m[11], m[12]]))
                    }),
                })
                .collect();
            Ok(ScreenUpdate::Monitors { showing: body[1], monitors })
        }
        Some(UPDATE_THUMBNAIL) if body.len() >= 2 => {
            Ok(ScreenUpdate::Thumbnail { monitor: body[1], png: body.split_off(2) })
        }
        // Shortcuts this build doesn't know are left out.
        Some(UPDATE_SHORTCUTS) => {
            Ok(ScreenUpdate::Shortcuts(body[1..].iter().filter_map(|&c| Shortcut::from_code(c)).collect()))
        }
        Some(UPDATE_SOUND) if body.len() == 2 => Ok(ScreenUpdate::Sound { shared: body[1] != 0 }),
        Some(UPDATE_AUDIO) => Ok(ScreenUpdate::Audio(body.split_off(1))),
        Some(UPDATE_SCROLL) if body.len() <= 1 + 128 * 1024 => Ok(ScreenUpdate::Scroll(body.split_off(1))),
        Some(UPDATE_PONG) if body.len() == 1 => Ok(ScreenUpdate::Pong),
        Some(UPDATE_REPORT) if body.len() <= 1024 => Ok(ScreenUpdate::Report(serde_json::from_slice(&body[1..])?)),
        Some(UPDATE_POINTER) if body.len() == 2 => match body[1] {
            0 => Ok(ScreenUpdate::Pointer(None)),
            code => PointerShape::from_code(code).map(|s| ScreenUpdate::Pointer(Some(s))).ok_or_else(bad),
        },
        _ => Err(bad()),
    }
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Relative pointer motion, in pixels.
    MouseMove {
        dx: i32,
        dy: i32,
    },
    /// The pointer to a spot on the screen being shown: 0 is the left or
    /// top edge, 65535 the right or bottom one.
    MouseTo {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    /// Wheel motion, in Windows' units: 120 a notch, less on smooth wheels
    /// and touchpads. Positive `dy` scrolls up, positive `dx` right.
    Wheel {
        dx: i32,
        dy: i32,
    },
    /// A key, as a USB HID usage code so it means the same key on every OS.
    Key {
        usage: u32,
        pressed: bool,
    },
    /// Text typed with the sender's keyboard layout, so it comes out as
    /// typed whatever layout the receiver uses. Keys that type nothing, and
    /// shortcuts, still go as [`InputEvent::Key`].
    Text(String),
    /// A shortcut the sender's own OS keeps to itself, so its keys never
    /// reach Otherdesk: the receiver does what it does.
    Shortcut(Shortcut),
}

/// What the watcher asks for with a button because it can't travel as
/// keys: Windows acts on most of these before any program sees them, and
/// ignores them when a program presses them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shortcut {
    /// Ctrl+Shift+Esc: Task Manager.
    TaskManager,
    /// Win+L: lock the computer.
    Lock,
    /// Ctrl+Alt+Del: Windows' security screen (lock, switch user, sign
    /// out, Task Manager), and how the sign-in screen is reached on
    /// computers that ask for it.
    CtrlAltDel,
    /// Moves the windows on the other monitors to the one being shown. No
    /// keys do this.
    BringWindows,
}

impl Shortcut {
    /// Every shortcut, in the order they are offered.
    pub const ALL: [Shortcut; 4] =
        [Shortcut::CtrlAltDel, Shortcut::TaskManager, Shortcut::Lock, Shortcut::BringWindows];

    /// What it does, for a button.
    pub fn name(self) -> &'static str {
        match self {
            Shortcut::TaskManager => "Task Manager",
            Shortcut::Lock => "Lock",
            Shortcut::CtrlAltDel => "Security",
            Shortcut::BringWindows => "Bring windows here",
        }
    }

    /// Its keys, as Windows writes them; none if it has none.
    pub fn keys(self) -> &'static [&'static str] {
        match self {
            Shortcut::TaskManager => &["Ctrl", "Shift", "Esc"],
            Shortcut::Lock => &["Win", "L"],
            Shortcut::CtrlAltDel => &["Ctrl", "Alt", "Del"],
            Shortcut::BringWindows => &[],
        }
    }

    /// Its number in [`ScreenUpdate::Shortcuts`]; never reused.
    fn code(self) -> u8 {
        match self {
            Shortcut::TaskManager => 1,
            Shortcut::Lock => 2,
            Shortcut::CtrlAltDel => 3,
            Shortcut::BringWindows => 4,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.code() == code)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("connection error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed message: {0}")]
    Malformed(#[from] serde_json::Error),
    #[error("a message of {0} bytes is over the limit")]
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
    read_json(r)
}

/// [`read_message`], of at most `most()` bytes: asked once a message starts
/// to arrive, however long that took, and before making room for it.
pub fn read_message_within<R: Read + ?Sized>(r: &mut R, most: impl FnOnce() -> usize) -> Result<Message, ProtoError> {
    read_json_within(r, most)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What computers on any two versions say to each other: this text never
    /// changes.
    #[test]
    fn older_and_newer_versions_understand_hello_and_update() {
        let same = |msg: Message, json: &str| {
            assert_eq!(serde_json::to_string(&msg).unwrap(), json);
            assert_eq!(serde_json::from_str::<Message>(json).unwrap(), msg);
        };
        let hello = |app| Message::Hello { version: 16, name: "desk-a".into(), trusted: true, port: 47_480, app };
        same(hello(None), r#"{"Hello":{"version":16,"name":"desk-a","trusted":true,"port":47480}}"#);
        same(
            hello(Some("0.6.2".into())),
            r#"{"Hello":{"version":16,"name":"desk-a","trusted":true,"port":47480,"app":"0.6.2"}}"#,
        );
        same(Message::Update, r#""Update""#);
        same(
            Message::Updating(UpdateReply::Started { from: "0.6.2".into(), to: "0.7.0".into() }),
            r#"{"Updating":{"Started":{"from":"0.6.2","to":"0.7.0"}}}"#,
        );
    }

    #[test]
    fn messages_survive_a_round_trip() {
        let messages = [
            Message::Hello {
                version: PROTOCOL_VERSION,
                name: "desk-a".into(),
                trusted: false,
                port: 47_480,
                app: None,
            },
            Message::Hello {
                version: PROTOCOL_VERSION,
                name: "desk-a".into(),
                trusted: true,
                port: 47_480,
                app: Some("0.2.0".into()),
            },
            Message::Update,
            Message::Updating(UpdateReply::Started { from: "0.1.0".into(), to: "0.2.0".into() }),
            Message::Updating(UpdateReply::UpToDate { version: "0.2.0".into() }),
            Message::Updating(UpdateReply::Refused("no".into())),
            Message::PairCommit([255; 32]),
            Message::PairNonce(std::array::from_fn(|i| i as u8)),
            Message::PairLater { seconds: 300 },
            Message::PairConfirm,
            Message::Ping,
            Message::Clipboard(ClipboardContent::Text("olÃ¡, outro desktop".into())),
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
            Message::Input(InputEvent::MouseTo { x: 0, y: 65535 }),
            Message::Input(InputEvent::Key { usage: 0x04, pressed: true }),
            Message::Input(InputEvent::Text("Ã§~Ã£".into())),
            Message::Input(InputEvent::Shortcut(Shortcut::Lock)),
            Message::Focus(true),
            Message::Watch {
                width: 1920,
                height: 1080,
                quality: StreamQuality::Saver,
                in_flight: 1,
                codecs: vec![VideoCodec::H264, VideoCodec::Av1],
                match_screen: true,
                sound: None,
                places: false,
                adaptive: None,
                tuning: None,
            },
            Message::Watch {
                width: 1,
                height: 1,
                quality: StreamQuality::Max,
                in_flight: 2,
                codecs: vec![],
                match_screen: false,
                sound: Some(false),
                places: true,
                adaptive: Some(Adaptive::Detail),
                tuning: Some(StreamTuning { fps: FrameRate::Fps120, ..Default::default() }),
            },
            Message::Sound(true),
            Message::Sound(false),
            Message::ScreenStart,
            Message::ScreenReady(37),
            Message::Listen(37),
            Message::FrameDone { decode_us: 9000, busy: true, feedback: None },
            Message::Visible(false),
            Message::ScreenError("off".into()),
            Message::Keyframe,
            Message::Shown,
            Message::ShowMonitor(1),
            Message::Drives(true),
            Message::OpenDrives,
            Message::DrivesStart,
            Message::DrivesError("off".into()),
            Message::Thumbnails(Some((320, 200))),
            Message::Thumbnails(None),
            Message::Macs(vec![[0x00, 0x1a, 0x2b, 0x3c, 0x4d, 0xff]]),
            Message::Internet(Some(InternetAddr {
                key: "ab".repeat(32),
                relay: Some("https://relay.example.com".into()),
            })),
            Message::Internet(None),
            Message::Input(InputEvent::Shortcut(Shortcut::CtrlAltDel)),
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

    /// Computers on any two versions must read each other's `Hello` and
    /// `Update`, or they couldn't update each other.
    #[test]
    fn hello_and_update_read_the_same_on_every_version() {
        let old = br#"{"Hello":{"version":14,"name":"old","trusted":true,"port":47480}}"#;
        let hello: Message = serde_json::from_slice(old).unwrap();
        assert_eq!(hello, Message::Hello { version: 14, name: "old".into(), trusted: true, port: 47_480, app: None });
        let newer = br#"{"Hello":{"version":99,"name":"new","trusted":false,"port":1,"app":"9.0.0","more":1}}"#;
        assert!(matches!(serde_json::from_slice(newer).unwrap(), Message::Hello { version: 99, app: Some(_), .. }));
        assert_eq!(serde_json::to_string(&Message::Update).unwrap(), r#""Update""#);
        assert_eq!(
            serde_json::to_string(&Message::Updating(UpdateReply::Started { from: "1".into(), to: "2".into() }))
                .unwrap(),
            r#"{"Updating":{"Started":{"from":"1","to":"2"}}}"#
        );
    }

    #[test]
    fn screen_updates_survive_a_round_trip() {
        let updates = [
            ScreenUpdate::Video {
                width: 1920,
                height: 1080,
                keyframe: true,
                format: VideoFormat::default(),
                data: vec![0, 0, 1, 0x65, 9],
            },
            ScreenUpdate::Video {
                width: 2,
                height: 2,
                keyframe: false,
                format: VideoFormat { codec: VideoCodec::Av1, full_chroma: true },
                data: vec![],
            },
            ScreenUpdate::Video {
                width: 64,
                height: 64,
                keyframe: true,
                format: VideoFormat { codec: VideoCodec::Lossless, full_chroma: true },
                data: vec![1, 0, 1, 0, 1, 0x80],
            },
            ScreenUpdate::Status("a tela estÃ¡ bloqueada".into()),
            ScreenUpdate::Idle,
            ScreenUpdate::Pointer(None),
            ScreenUpdate::Pointer(Some(PointerShape::Arrow)),
            ScreenUpdate::Pointer(Some(PointerShape::Help)),
            ScreenUpdate::Monitors {
                showing: 1,
                monitors: vec![
                    Monitor { width: 1920, height: 1080, primary: false, place: None },
                    Monitor { width: 2880, height: 1800, primary: true, place: None },
                ],
            },
            ScreenUpdate::Monitors {
                showing: 0,
                monitors: vec![
                    Monitor { width: 1920, height: 1080, primary: false, place: Some((-1920, 360)) },
                    Monitor { width: 2880, height: 1800, primary: true, place: Some((0, 0)) },
                ],
            },
            ScreenUpdate::Monitors { showing: 0, monitors: vec![] },
            ScreenUpdate::Thumbnail { monitor: 1, png: vec![0x89, b'P', b'N', b'G'] },
            ScreenUpdate::Thumbnail { monitor: 0, png: vec![] },
            ScreenUpdate::Shortcuts(Shortcut::ALL.to_vec()),
            ScreenUpdate::Shortcuts(vec![]),
            ScreenUpdate::Sound { shared: true },
            ScreenUpdate::Sound { shared: false },
            ScreenUpdate::Audio(vec![0xFC, 0xFF, 0xFE]),
            ScreenUpdate::Audio(vec![]),
            ScreenUpdate::Scroll(vec![1, 2, 3]),
            ScreenUpdate::Pong,
            ScreenUpdate::Report(StreamReport {
                encoder: Engine::Mixed,
                encode_p95: Some(7240),
                fallback: Some(Fallback::Chroma),
                ..Default::default()
            }),
        ];
        let mut wire = Vec::new();
        for u in &updates {
            write_update(&mut wire, u).unwrap();
        }
        let mut reader = wire.as_slice();
        for u in &updates {
            assert_eq!(&read_update(&mut reader).unwrap(), u);
        }
    }

    /// Sound comes without a new protocol version: a watcher from before
    /// it sends no `sound`, and a screen's side from before it ignores the
    /// field.
    #[test]
    fn watching_with_sound_reads_on_both_sides_of_it() {
        let old = br#"{"Watch":{"width":8,"height":8,"quality":"Max","in_flight":1,"codecs":["H264"]}}"#;
        let Message::Watch { sound, match_screen, .. } = serde_json::from_slice(old).unwrap() else {
            panic!("not a Watch");
        };
        assert_eq!((sound, match_screen), (None, false));
        let quiet = Message::Watch {
            width: 8,
            height: 8,
            quality: StreamQuality::Max,
            in_flight: 1,
            codecs: vec![],
            match_screen: false,
            sound: None,
            places: false,
            adaptive: None,
            tuning: None,
        };
        assert!(!serde_json::to_string(&quiet).unwrap().contains("sound"));
        assert!(!serde_json::to_string(&quiet).unwrap().contains("places"));

        // `Watch` as builds before sound read it.
        #[derive(Deserialize)]
        #[allow(dead_code)]
        enum Before {
            Watch {
                width: u16,
                height: u16,
                quality: StreamQuality,
                in_flight: u8,
                codecs: Vec<VideoCodec>,
                #[serde(default)]
                match_screen: bool,
            },
        }
        let Message::Watch { width, height, quality, in_flight, codecs, match_screen, .. } = quiet else {
            unreachable!()
        };
        let asking = Message::Watch {
            width,
            height,
            quality,
            in_flight,
            codecs,
            match_screen,
            sound: Some(true),
            places: true,
            adaptive: Some(Adaptive::Detail),
            tuning: Some(StreamTuning::default()),
        };
        let json = serde_json::to_vec(&asking).unwrap();
        assert!(matches!(serde_json::from_slice(&json).unwrap(), Before::Watch { width: 8, .. }));
    }

    #[test]
    fn stream_extensions_are_optional_in_both_directions() {
        let watch =
            r#"{"Watch":{"width":8,"height":8,"quality":"Max","in_flight":2,"codecs":["H264"],"adaptive":"Detail"}}"#;
        assert!(matches!(serde_json::from_str(watch).unwrap(), Message::Watch { tuning: None, .. }));
        let ack = r#"{"FrameDone":{"decode_us":4100,"busy":false}}"#;
        let old: Message = serde_json::from_str(ack).unwrap();
        assert_eq!(old, Message::FrameDone { decode_us: 4100, busy: false, feedback: None });
        assert_eq!(serde_json::to_string(&old).unwrap(), ack);
        #[derive(Deserialize)]
        enum Before {
            FrameDone { decode_us: u32, busy: bool },
        }
        let new = Message::FrameDone {
            decode_us: 9100,
            busy: true,
            feedback: Some(FrameFeedback { decoder: Engine::Hardware, ..Default::default() }),
        };
        let json = serde_json::to_vec(&new).unwrap();
        assert!(matches!(serde_json::from_slice(&json).unwrap(), Before::FrameDone { decode_us: 9100, busy: true }));
        assert_eq!(serde_json::from_str::<StreamTuning>("{}").unwrap(), StreamTuning::default());
    }

    /// Places come without a new protocol version too: a watcher from
    /// before them sends no `places` and is sent monitors as before.
    #[test]
    fn monitors_without_places_read_as_before() {
        let old = br#"{"Watch":{"width":8,"height":8,"quality":"Max","in_flight":1,"codecs":["H264"]}}"#;
        let Message::Watch { places, .. } = serde_json::from_slice(old).unwrap() else { panic!("not a Watch") };
        assert!(!places);
        // One monitor without a place: none are sent, in the old layout.
        let mixed = ScreenUpdate::Monitors {
            showing: 0,
            monitors: vec![
                Monitor { width: 1920, height: 1080, primary: true, place: Some((0, 0)) },
                Monitor { width: 1280, height: 1024, primary: false, place: None },
            ],
        };
        let mut wire = Vec::new();
        write_update(&mut wire, &mixed).unwrap();
        assert_eq!(wire[4], UPDATE_MONITORS);
        assert_eq!(wire.len(), 4 + 3 + 2 * 5);
        let ScreenUpdate::Monitors { monitors, .. } = read_update(&mut wire.as_slice()).unwrap() else {
            panic!("not monitors")
        };
        assert!(monitors.iter().all(|m| m.place.is_none()));
    }

    #[test]
    fn a_drag_passes_to_the_monitor_that_touches_that_edge_there() {
        //  [ 0: 1920x1080 at -1920,120 ][ 1: 2560x1440 main ][ 2: 1080x1920 at 2560,-240 ]
        //                               [ 3: 1920x1080 at 320,1440 ]
        let m = |w, h, x, y| Monitor { width: w, height: h, primary: (x, y) == (0, 0), place: Some((x, y)) };
        let all = [m(1920, 1080, -1920, 120), m(2560, 1440, 0, 0), m(1080, 1920, 2560, -240), m(1920, 1080, 320, 1440)];
        assert_eq!(Monitor::beside(&all, 1, Side::Left, 500), Some(0));
        // Above monitor 0's top edge: nothing there to pass into.
        assert_eq!(Monitor::beside(&all, 1, Side::Left, 60), None);
        assert_eq!(Monitor::beside(&all, 1, Side::Right, 0), Some(2));
        assert_eq!(Monitor::beside(&all, 1, Side::Bottom, 1000), Some(3));
        assert_eq!(Monitor::beside(&all, 1, Side::Bottom, 100), None);
        assert_eq!(Monitor::beside(&all, 1, Side::Top, 1000), None);
        assert_eq!(Monitor::beside(&all, 0, Side::Right, 500), Some(1));
        assert_eq!(Monitor::beside(&all, 3, Side::Top, 2000), Some(1));
        // Places unknown: nowhere.
        let unknown = all.map(|m| Monitor { place: None, ..m });
        assert_eq!(Monitor::beside(&unknown, 1, Side::Left, 500), None);
    }

    #[test]
    fn drive_requests_and_replies_carry_their_bytes() {
        let info = FsInfo {
            name: "notas.txt".into(),
            dir: false,
            size: 5,
            attributes: 0x20,
            created: 1,
            accessed: 2,
            modified: 3,
            label: None,
        };
        let requests = [
            (FsRequest { id: 1, op: FsOp::List { path: "C/Users".into() } }, vec![]),
            (FsRequest { id: 2, op: FsOp::Write { handle: 7, offset: None, len: 3, within: false } }, vec![1, 2, 3]),
            (FsRequest { id: 3, op: FsOp::Rename { from: "C/a".into(), to: "C/b".into(), replace: true } }, vec![]),
        ];
        let drive = FsInfo { name: "C".into(), dir: true, label: Some("OS".into()), ..info.clone() };
        let replies = [
            (FsReply { id: 1, result: Ok(FsOk::List(vec![info.clone(), drive])) }, vec![]),
            (FsReply { id: 2, result: Ok(FsOk::Data { len: 4 }) }, vec![9, 8, 7, 6]),
            (FsReply { id: 3, result: Err(FsError::Other("não".into())) }, vec![]),
            (FsReply { id: 4, result: Ok(FsOk::Written { len: 3, info }) }, vec![]),
        ];
        let mut wire = Vec::new();
        for (r, data) in &requests {
            write_fs_request(&mut wire, r, data).unwrap();
        }
        let mut reader = wire.as_slice();
        for r in &requests {
            assert_eq!(&read_fs_request(&mut reader).unwrap(), r);
        }
        let mut wire = Vec::new();
        for (r, data) in &replies {
            write_fs_reply(&mut wire, r, data).unwrap();
        }
        let mut reader = wire.as_slice();
        for r in &replies {
            assert_eq!(&read_fs_reply(&mut reader).unwrap(), r);
        }
    }

    #[test]
    fn a_drive_label_is_optional_both_ways() {
        // From a computer that doesn't send labels.
        let old = r#"{"name":"C","dir":true,"size":0,"attributes":16,"created":0,"accessed":0,"modified":0}"#;
        let info: FsInfo = serde_json::from_str(old).unwrap();
        assert_eq!(info.label, None);
        // And none is sent for files, which older computers expect.
        assert!(!serde_json::to_string(&info).unwrap().contains("label"));
    }

    #[test]
    fn oversized_frames_are_rejected_before_allocating() {
        let wire = u32::MAX.to_be_bytes();
        let err = read_message(&mut wire.as_slice()).unwrap_err();
        assert!(matches!(err, ProtoError::TooLarge(_)));
        // And ones over what the caller takes, with none of it read.
        let wire = encode_frame(&Message::PairConfirm).unwrap();
        let mut rest = wire.as_slice();
        let err = read_message_within(&mut rest, || 4).unwrap_err();
        assert!(matches!(err, ProtoError::TooLarge(n) if n == wire.len() - 4 && rest.len() == n));
        assert_eq!(read_message_within(&mut wire.as_slice(), || 100).unwrap(), Message::PairConfirm);
    }
}
