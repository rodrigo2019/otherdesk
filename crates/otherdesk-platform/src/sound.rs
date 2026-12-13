//! Sound: what plays on one computer, heard on the other while its screen
//! shows there.
//!
//! The computer whose screen shows captures what its speakers get
//! ([`SoundCapture`]), cuts it into 10 ms frames and compresses each with
//! Opus ([`SoundEncoder`]); the one watching decompresses them
//! ([`SoundDecoder`]) and plays them ([`SoundPlayer`]), keeping only a
//! little waiting ([`SoundQueue`]) so the sound stays with the picture.
//!
//! Sound is always 48 kHz stereo: 32-bit floats from -1 to 1, the two
//! channels interleaved (left, right, left…).

// Opus is libopus translated from C: its calls are unsafe.
#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::time::Duration;

use crate::{PlatformError, Result};

pub const SOUND_RATE: u32 = 48_000;
pub const SOUND_CHANNELS: usize = 2;
/// Samples (both channels counted) in one frame: the 10 ms each Opus
/// packet holds. Short frames keep the delay down.
pub const SOUND_FRAME: usize = sound_samples(10);

/// Samples (both channels counted) in `ms` milliseconds of sound.
pub const fn sound_samples(ms: u32) -> usize {
    (SOUND_RATE / 1000 * ms) as usize * SOUND_CHANNELS
}

/// Opus' bitrate for 48 kHz stereo: music sounds as it does there, for
/// about 1% of what the picture takes on the slowest quality.
const BITRATE: i32 = 128_000;
/// The largest packet Opus makes of one frame.
const MOST_PACKET: usize = 1276;
/// The longest a packet can last: 120 ms.
const MOST_DECODED: usize = sound_samples(120);

/// Where the sound playing on this computer is captured: what its speakers
/// (the default output) get.
pub trait SoundCapture: Send {
    /// Waits up to `timeout` for sound, then adds what played since the
    /// last read to `out`. Nothing is added while nothing plays.
    fn read(&mut self, out: &mut Vec<f32>, timeout: Duration) -> Result<()>;
}

/// Plays another computer's sound on this one's speakers (the default
/// output), as it comes.
pub trait SoundPlayer: Send {
    /// Plays `samples` after what is already waiting (see [`SoundQueue`]).
    fn play(&mut self, samples: &[f32]);
    /// Drops what is waiting to be played: the sound was muted.
    fn clear(&mut self);
}

fn opus_error(doing: &str, code: i32) -> PlatformError {
    PlatformError::Os(format!("{doing}: Opus error {code}"))
}

/// Compresses sound, one [`SOUND_FRAME`] at a time, with Opus.
pub struct SoundEncoder(*mut unsafe_libopus::OpusEncoder);

// SAFETY: the encoder is memory of its own, used through `&mut self` only.
unsafe impl Send for SoundEncoder {}

impl SoundEncoder {
    pub fn new() -> Result<Self> {
        let mut error = 0;
        // Opus' lowest delay (2.5 ms ahead): music and voices alike, as
        // whatever plays there plays.
        // SAFETY: plain arguments; the encoder is checked before use.
        let st = unsafe {
            unsafe_libopus::opus_encoder_create(
                SOUND_RATE as i32,
                SOUND_CHANNELS as i32,
                unsafe_libopus::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut error,
            )
        };
        if st.is_null() || error != unsafe_libopus::OPUS_OK {
            return Err(opus_error("making a sound encoder", error));
        }
        let encoder = SoundEncoder(st);
        // SAFETY: a live encoder; the request takes one `i32`.
        let set = unsafe { unsafe_libopus::opus_encoder_ctl!(st, unsafe_libopus::OPUS_SET_BITRATE_REQUEST, BITRATE) };
        if set != unsafe_libopus::OPUS_OK {
            return Err(opus_error("setting the sound's bitrate", set));
        }
        Ok(encoder)
    }

    /// Compresses one frame of [`SOUND_FRAME`] samples into a packet.
    pub fn encode(&mut self, frame: &[f32]) -> Result<Vec<u8>> {
        if frame.len() != SOUND_FRAME {
            return Err(PlatformError::Os(format!("a sound frame is {SOUND_FRAME} samples, not {}", frame.len())));
        }
        let mut packet = vec![0u8; MOST_PACKET];
        // SAFETY: a live encoder, a whole frame in, room for any packet out.
        let len = unsafe {
            unsafe_libopus::opus_encode_float(
                self.0,
                frame.as_ptr(),
                (SOUND_FRAME / SOUND_CHANNELS) as i32,
                packet.as_mut_ptr(),
                MOST_PACKET as i32,
            )
        };
        let len = usize::try_from(len).map_err(|_| opus_error("compressing sound", len))?;
        packet.truncate(len);
        Ok(packet)
    }
}

impl Drop for SoundEncoder {
    fn drop(&mut self) {
        // SAFETY: made by `opus_encoder_create`, destroyed once.
        unsafe { unsafe_libopus::opus_encoder_destroy(self.0) }
    }
}

/// Decompresses the packets of a [`SoundEncoder`].
pub struct SoundDecoder {
    st: *mut unsafe_libopus::OpusDecoder,
    decoded: Vec<f32>,
}

// SAFETY: the decoder is memory of its own, used through `&mut self` only.
unsafe impl Send for SoundDecoder {}

impl SoundDecoder {
    pub fn new() -> Result<Self> {
        let mut error = 0;
        // SAFETY: plain arguments; the decoder is checked before use.
        let st = unsafe { unsafe_libopus::opus_decoder_create(SOUND_RATE as i32, SOUND_CHANNELS as i32, &mut error) };
        if st.is_null() || error != unsafe_libopus::OPUS_OK {
            return Err(opus_error("making a sound decoder", error));
        }
        Ok(SoundDecoder { st, decoded: vec![0.0; MOST_DECODED] })
    }

    /// The sound in `packet`: [`SOUND_FRAME`] samples for a packet of a
    /// [`SoundEncoder`], none for an empty one.
    pub fn decode(&mut self, packet: &[u8]) -> Result<&[f32]> {
        // Opus takes no packet as a lost one, and makes up sound for it.
        if packet.is_empty() {
            return Ok(&[]);
        }
        let len =
            i32::try_from(packet.len()).map_err(|_| opus_error("decompressing sound", unsafe_libopus::OPUS_BAD_ARG))?;
        // SAFETY: a live decoder, the whole packet in, room for the longest
        // packet out.
        let frames = unsafe {
            unsafe_libopus::opus_decode_float(
                self.st,
                packet.as_ptr(),
                len,
                self.decoded.as_mut_ptr(),
                (MOST_DECODED / SOUND_CHANNELS) as i32,
                0,
            )
        };
        let frames = usize::try_from(frames).map_err(|_| opus_error("decompressing sound", frames))?;
        Ok(&self.decoded[..frames * SOUND_CHANNELS])
    }
}

impl Drop for SoundDecoder {
    fn drop(&mut self) {
        // SAFETY: made by `opus_decoder_create`, destroyed once.
        unsafe { unsafe_libopus::opus_decoder_destroy(self.st) }
    }
}

/// How much sound waits before it starts playing: enough to ride out the
/// network's unevenness, little enough to stay with the picture.
pub const AHEAD: usize = sound_samples(40);
/// More than this waiting (the network stalled, then caught up) and the
/// oldest is dropped, down to [`AHEAD`]: late sound is skipped, never
/// heard late.
pub const MOST_AHEAD: usize = sound_samples(150);
/// Playing for this long with more than [`AHEAD`] and [`SLACK`] waiting
/// all along, the excess is dropped: the two computers' clocks never tick
/// quite alike, and the sound would slowly fall behind.
const LOOK: usize = sound_samples(1000);
const SLACK: usize = sound_samples(20);

/// Sound waiting to be played. It starts once [`AHEAD`] is waiting (or
/// what came stopped coming), and never lets much pile up. Once it runs
/// out it waits for [`AHEAD`] again: the computer sends nothing while
/// nothing plays there, so each sound starts the same little time after
/// it plays there.
#[derive(Debug, Default)]
pub struct SoundQueue {
    waiting: VecDeque<f32>,
    playing: bool,
    /// The least waiting while `pulled` samples were played.
    least: usize,
    pulled: usize,
    /// Samples played (or silence) since sound last came.
    since_came: usize,
}

impl SoundQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds sound that came.
    pub fn push(&mut self, samples: &[f32]) {
        self.waiting.extend(samples);
        self.since_came = 0;
        if self.waiting.len() > MOST_AHEAD {
            self.keep(AHEAD);
        }
    }

    /// Fills `out` with what plays next: the sound waiting, silence while
    /// there is none (or not enough yet to start).
    pub fn pull(&mut self, out: &mut [f32]) {
        self.since_came = self.since_came.saturating_add(out.len());
        if !self.playing {
            let stopped_coming = !self.waiting.is_empty() && self.since_came >= AHEAD;
            if self.waiting.len() < AHEAD && !stopped_coming {
                out.fill(0.0);
                return;
            }
            self.playing = true;
            self.least = usize::MAX;
            self.pulled = 0;
        }
        let n = out.len().min(self.waiting.len());
        for (o, s) in out.iter_mut().zip(self.waiting.drain(..n)) {
            *o = s;
        }
        out[n..].fill(0.0);
        if n < out.len() {
            // Ran out: wait for enough again.
            self.playing = false;
            return;
        }
        self.least = self.least.min(self.waiting.len());
        self.pulled += out.len();
        if self.pulled >= LOOK {
            if self.least > AHEAD + SLACK {
                let keep = self.waiting.len() - (self.least - AHEAD);
                self.keep(keep);
            }
            self.least = usize::MAX;
            self.pulled = 0;
        }
    }

    /// Drops everything waiting.
    pub fn clear(&mut self) {
        self.waiting.clear();
        self.playing = false;
    }

    /// Samples waiting to be played.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Drops the oldest sound, keeping the newest `keep` samples (whole
    /// pairs of left and right).
    fn keep(&mut self, keep: usize) {
        let extra = self.waiting.len().saturating_sub(keep) / SOUND_CHANNELS * SOUND_CHANNELS;
        self.waiting.drain(..extra);
        self.least = self.least.min(self.waiting.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `frames` frames of a `hz` tone, the same on both channels.
    fn tone(hz: f32, frames: usize) -> Vec<f32> {
        (0..frames * SOUND_FRAME / 2)
            .flat_map(|i| {
                let s = (i as f32 * hz * std::f32::consts::TAU / SOUND_RATE as f32).sin() * 0.5;
                [s, s]
            })
            .collect()
    }

    fn energy(samples: &[f32]) -> f32 {
        samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32
    }

    #[test]
    fn sound_survives_opus_both_ways() {
        let mut encoder = SoundEncoder::new().unwrap();
        let mut decoder = SoundDecoder::new().unwrap();
        let sound = tone(440.0, 50);
        let mut heard = Vec::new();
        let mut bytes = 0;
        for frame in sound.chunks(SOUND_FRAME) {
            let packet = encoder.encode(frame).unwrap();
            assert!(!packet.is_empty() && packet.len() <= MOST_PACKET);
            bytes += packet.len();
            heard.extend_from_slice(decoder.decode(&packet).unwrap());
        }
        assert_eq!(heard.len(), sound.len());
        // Opus delays the sound a little; past that, it is the same tone,
        // as loud.
        let skip = SOUND_FRAME * 5;
        let (sent, got) = (energy(&sound[skip..]), energy(&heard[skip..]));
        assert!((got / sent - 1.0).abs() < 0.1, "sent {sent}, heard {got}");
        // About the bitrate asked: 0.5 s at 128 kbit/s is 8 KB.
        assert!((4_000..12_000).contains(&bytes), "{bytes} bytes for half a second");
    }

    #[test]
    fn a_frame_is_ten_milliseconds_and_nothing_decodes_to_nothing() {
        let mut encoder = SoundEncoder::new().unwrap();
        assert!(encoder.encode(&[0.0; 100]).is_err());
        let mut decoder = SoundDecoder::new().unwrap();
        assert!(decoder.decode(&[]).unwrap().is_empty());
        let silence = encoder.encode(&[0.0; SOUND_FRAME]).unwrap();
        assert!(decoder.decode(&silence).unwrap().iter().all(|s| s.abs() < 1e-3));
    }

    #[test]
    fn sound_waits_a_little_before_it_plays() {
        let mut q = SoundQueue::new();
        let mut out = vec![1.0; SOUND_FRAME];
        q.push(&vec![0.5; AHEAD - SOUND_FRAME]);
        q.pull(&mut out);
        assert!(out.iter().all(|&s| s == 0.0), "played before enough came");
        q.push(&vec![0.5; SOUND_FRAME]);
        q.pull(&mut out);
        assert!(out.iter().all(|&s| s == 0.5));
        assert_eq!(q.waiting(), AHEAD - SOUND_FRAME);
    }

    #[test]
    fn a_short_sound_plays_even_when_nothing_follows() {
        let mut q = SoundQueue::new();
        let mut out = vec![0.0; SOUND_FRAME];
        q.push(&vec![0.5; SOUND_FRAME]);
        let mut played = 0;
        for _ in 0..10 {
            q.pull(&mut out);
            played += out.iter().filter(|&&s| s == 0.5).count();
        }
        assert_eq!(played, SOUND_FRAME);
    }

    #[test]
    fn sound_that_piles_up_is_skipped_not_heard_late() {
        let mut q = SoundQueue::new();
        // The network stalled, then delivered more than half a second at
        // once.
        q.push(&vec![0.1; sound_samples(400)]);
        q.push(&vec![0.9; sound_samples(200)]);
        assert_eq!(q.waiting(), AHEAD);
        let mut out = vec![0.0; SOUND_FRAME];
        q.pull(&mut out);
        assert!(out.iter().all(|&s| s == 0.9), "the newest sound plays");
    }

    #[test]
    fn sound_catches_up_when_the_clocks_drift() {
        let mut q = SoundQueue::new();
        let mut out = vec![0.0; SOUND_FRAME];
        // The other computer's clock runs fast: a little more comes than
        // plays, every time.
        let more = SOUND_FRAME + 2 * SOUND_CHANNELS;
        q.push(&vec![0.5; AHEAD]);
        let mut most = 0;
        for _ in 0..3000 {
            q.push(&vec![0.5; more]);
            q.pull(&mut out);
            most = most.max(q.waiting());
        }
        assert!(most <= AHEAD + SLACK + 2 * more, "{most} samples waited");
        assert!(q.waiting() >= AHEAD, "it never runs dry");
    }

    #[test]
    fn running_out_waits_for_enough_again() {
        let mut q = SoundQueue::new();
        let mut out = vec![0.0; SOUND_FRAME];
        q.push(&vec![0.5; AHEAD]);
        for _ in 0..AHEAD / SOUND_FRAME {
            q.pull(&mut out);
        }
        q.pull(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        q.push(&vec![0.5; SOUND_FRAME]);
        q.pull(&mut out);
        assert!(out.iter().all(|&s| s == 0.0), "started again before enough came");
        q.clear();
        assert_eq!(q.waiting(), 0);
    }
}
