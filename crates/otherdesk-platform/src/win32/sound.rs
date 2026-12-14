//! Sound on Windows, through WASAPI: what the speakers get, captured
//! ("loopback"), and another computer's sound played on them.
//!
//! Each runs on a thread of its own, which owns its COM objects and follows
//! the default output when it changes (headphones plugged in, say). Both
//! ask Windows for 48 kHz stereo floats, converted from and to whatever the
//! device runs at; where capturing can't be converted so, it is converted
//! here.

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::GUID;

use crate::Result;
use crate::sound::{SOUND_CHANNELS, SOUND_RATE, SoundCapture, SoundPlayer, SoundQueue};

/// `WAVE_FORMAT_IEEE_FLOAT` and `WAVE_FORMAT_EXTENSIBLE`.
const FLOAT_TAG: u16 = 3;
const EXTENSIBLE_TAG: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// In 100-nanosecond steps: what Windows keeps for us while we don't
/// read (capturing), and how much waits to be played (playing).
const CAPTURE_BUFFER: i64 = 2_000_000;
const PLAY_BUFFER: i64 = 200_000;
/// How often to look for another default output.
const CHECK_DEVICE_EVERY: Duration = Duration::from_secs(1);
/// Wait after the device failed (unplugged) before opening it again.
const REOPEN_AFTER: Duration = Duration::from_millis(500);

/// 48 kHz stereo floats.
fn wanted_format() -> WAVEFORMATEX {
    let block = (SOUND_CHANNELS * 4) as u16;
    WAVEFORMATEX {
        wFormatTag: FLOAT_TAG,
        nChannels: SOUND_CHANNELS as u16,
        nSamplesPerSec: SOUND_RATE,
        nAvgBytesPerSec: SOUND_RATE * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

fn init_com() {
    // SAFETY: plain call; failing only if this thread already chose
    // otherwise, which COM's objects here are fine with.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// The default output, and its ID to notice when another one becomes it.
fn default_output() -> windows::core::Result<(IMMDevice, String)> {
    // SAFETY: plain COM calls; the ID's memory is freed once copied.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = device.GetId()?;
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok((device, text))
    }
}

fn output_changed(from: &str) -> bool {
    default_output().map_or(true, |(_, id)| id != from)
}

/// Starts `run` on a thread of its own, returning once it opened its device
/// (or failed to).
fn start<T: Send + 'static>(
    name: &str,
    run: impl FnOnce(SyncSender<std::result::Result<(), String>>) -> T + Send + 'static,
) -> Result<JoinHandle<T>> {
    let (ready, opened) = mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || run(ready))
        .map_err(|e| crate::PlatformError::Os(format!("starting sound: {e}")))?;
    match opened.recv() {
        Ok(Ok(())) => Ok(thread),
        Ok(Err(e)) => Err(crate::PlatformError::Os(e)),
        Err(_) => Err(crate::PlatformError::Os("sound stopped as it started".into())),
    }
}

/// What the speakers get, as it plays.
pub(crate) struct Loopback {
    came: Receiver<std::result::Result<Vec<f32>, String>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Loopback {
    pub fn new() -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (out, came) = mpsc::sync_channel(64);
        let thread_stop = stop.clone();
        let thread = start("otherdesk-sound-in", move |ready| {
            init_com();
            let mut open = match Capturing::open() {
                Ok(c) => {
                    let _ = ready.send(Ok(()));
                    Some(c)
                }
                Err(e) => {
                    let _ = ready.send(Err(format!("can't capture this computer's sound: {e}")));
                    return;
                }
            };
            let mut checked = Instant::now();
            let mut samples = Vec::new();
            while !thread_stop.load(Ordering::SeqCst) {
                let Some(c) = &mut open else {
                    std::thread::sleep(REOPEN_AFTER);
                    open = Capturing::open().ok();
                    continue;
                };
                if checked.elapsed() > CHECK_DEVICE_EVERY {
                    checked = Instant::now();
                    if output_changed(&c.device) {
                        open = Capturing::open().ok();
                        continue;
                    }
                }
                match c.read(&mut samples) {
                    Ok(()) if samples.is_empty() => std::thread::sleep(Duration::from_millis(5)),
                    Ok(()) => {
                        // Full when nobody reads: what is captured then
                        // is late anyway.
                        let _ = out.try_send(Ok(std::mem::take(&mut samples)));
                    }
                    // Unplugged, say: open the default output again.
                    Err(_) => open = None,
                }
            }
        })?;
        Ok(Loopback { came, stop, thread: Some(thread) })
    }
}

impl SoundCapture for Loopback {
    fn read(&mut self, out: &mut Vec<f32>, timeout: Duration) -> Result<()> {
        let first = match self.came.recv_timeout(timeout) {
            Ok(got) => got,
            Err(RecvTimeoutError::Timeout) => return Ok(()),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(crate::PlatformError::Os("capturing sound stopped".into()));
            }
        };
        out.extend(first.map_err(crate::PlatformError::Os)?);
        while let Ok(more) = self.came.try_recv() {
            out.extend(more.map_err(crate::PlatformError::Os)?);
        }
        Ok(())
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A loopback stream open on the default output.
struct Capturing {
    device: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// The device's channels, when Windows doesn't convert for us.
    convert: Option<Convert>,
}

impl Capturing {
    fn open() -> windows::core::Result<Self> {
        let (device, id) = default_output()?;
        // SAFETY: plain COM calls on objects made here; the mix format's
        // memory is freed once read.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let wanted = wanted_format();
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            let convert = match client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, CAPTURE_BUFFER, 0, &wanted, None) {
                Ok(()) => None,
                Err(_) => {
                    // Windows won't convert for us: take the device's own
                    // format, if floats.
                    let client_again: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                    let mix = client_again.GetMixFormat()?;
                    let convert = Convert::of(mix);
                    let opened = client_again.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        CAPTURE_BUFFER,
                        0,
                        mix,
                        None,
                    );
                    CoTaskMemFree(Some(mix as *const _));
                    opened?;
                    let convert =
                        convert.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
                    let capture = client_again.GetService()?;
                    client_again.Start()?;
                    return Ok(Capturing { device: id, client: client_again, capture, convert: Some(convert) });
                }
            };
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Capturing { device: id, client, capture, convert })
        }
    }

    /// Adds what was captured since the last read to `out`, as 48 kHz
    /// stereo.
    fn read(&mut self, out: &mut Vec<f32>) -> windows::core::Result<()> {
        let channels = self.convert.as_ref().map_or(SOUND_CHANNELS, |c| c.channels);
        let mut raw = Vec::new();
        // SAFETY: each buffer is read within its frames and channels, then
        // released.
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let len = frames as usize * channels;
                let target = if self.convert.is_some() { &mut raw } else { &mut *out };
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    target.resize(target.len() + len, 0.0);
                } else {
                    target.extend_from_slice(std::slice::from_raw_parts(data as *const f32, len));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        if let Some(c) = &mut self.convert {
            c.push(&raw, out);
        }
        Ok(())
    }
}

impl Drop for Capturing {
    fn drop(&mut self) {
        // SAFETY: stopping our own stream.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Turns a device's own floats (any rate, any channels) into 48 kHz
/// stereo: its first two channels (front left and right; a single one on
/// both), at the rate made by straight lines between samples.
#[derive(Debug)]
struct Convert {
    channels: usize,
    /// Input samples per output sample.
    step: f64,
    /// Where the next output sample is, in input frames from the first of
    /// the next input; -1 is `last`.
    at: f64,
    last: [f32; 2],
}

impl Convert {
    /// For the format at `format`, if it is floats.
    ///
    /// # Safety
    /// `format` points to a `WAVEFORMATEX`, and a `WAVEFORMATEXTENSIBLE`
    /// when its tag says so.
    unsafe fn of(format: *const WAVEFORMATEX) -> Option<Self> {
        // SAFETY: as the caller promises; read unaligned, as it is packed.
        let f = unsafe { std::ptr::read_unaligned(format) };
        let float = match f.wFormatTag {
            FLOAT_TAG => true,
            EXTENSIBLE_TAG => {
                // SAFETY: the tag says it is the larger structure.
                let x = unsafe { std::ptr::read_unaligned(format as *const WAVEFORMATEXTENSIBLE) };
                let sub = x.SubFormat;
                sub == FLOAT_SUBTYPE
            }
            _ => false,
        };
        (float && f.wBitsPerSample == 32 && f.nChannels > 0 && f.nSamplesPerSec > 0)
            .then(|| Convert::new(usize::from(f.nChannels), f.nSamplesPerSec))
    }

    fn new(channels: usize, rate: u32) -> Self {
        Convert { channels, step: f64::from(rate) / f64::from(SOUND_RATE), at: 0.0, last: [0.0; 2] }
    }

    fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let frames = input.len() / self.channels;
        if frames == 0 {
            return;
        }
        let frame = |i: isize| -> [f32; 2] {
            if i < 0 {
                return self.last;
            }
            let f = &input[i as usize * self.channels..][..self.channels];
            [f[0], *f.get(1).unwrap_or(&f[0])]
        };
        while self.at < (frames - 1) as f64 {
            let i = self.at.floor();
            let t = (self.at - i) as f32;
            let (a, b) = (frame(i as isize), frame(i as isize + 1));
            out.extend([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            self.at += self.step;
        }
        self.last = frame(frames as isize - 1);
        self.at -= frames as f64;
    }
}

/// Plays sound on the default output, from a [`SoundQueue`].
pub(crate) struct Speakers {
    queue: Arc<Mutex<SoundQueue>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Speakers {
    pub fn new() -> Result<Self> {
        let queue = Arc::new(Mutex::new(SoundQueue::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_queue, thread_stop) = (queue.clone(), stop.clone());
        let thread = start("otherdesk-speakers", move |ready| {
            init_com();
            let mut open = match Playing::open() {
                Ok(p) => {
                    let _ = ready.send(Ok(()));
                    Some(p)
                }
                Err(e) => {
                    let _ = ready.send(Err(format!("can't play sound here: {e}")));
                    return;
                }
            };
            let mut checked = Instant::now();
            while !thread_stop.load(Ordering::SeqCst) {
                let Some(p) = &mut open else {
                    std::thread::sleep(REOPEN_AFTER);
                    open = Playing::open().ok();
                    continue;
                };
                if checked.elapsed() > CHECK_DEVICE_EVERY {
                    checked = Instant::now();
                    if output_changed(&p.device) {
                        open = Playing::open().ok();
                        continue;
                    }
                }
                if p.feed(&thread_queue).is_err() {
                    open = None;
                }
            }
        })?;
        Ok(Speakers { queue, stop, thread: Some(thread) })
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, SoundQueue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl SoundPlayer for Speakers {
    fn play(&mut self, samples: &[f32]) {
        self.queue().push(samples);
    }

    fn clear(&mut self) {
        self.queue().clear();
    }
}

impl Drop for Speakers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A stream open on the default output, asking for more as it plays.
struct Playing {
    device: String,
    client: IAudioClient,
    render: IAudioRenderClient,
    /// Set by Windows each time it wants more.
    wants: HANDLE,
    frames: u32,
}

impl Playing {
    fn open() -> windows::core::Result<Self> {
        let (device, id) = default_output()?;
        // SAFETY: plain COM calls on objects made here.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, PLAY_BUFFER, 0, &wanted_format(), None)?;
            let render = client.GetService()?;
            let frames = client.GetBufferSize()?;
            let wants = CreateEventW(None, false, false, None)?;
            // Closed with it, from here on.
            let playing = Playing { device: id, client, render, wants, frames };
            playing.client.SetEventHandle(wants)?;
            playing.client.Start()?;
            Ok(playing)
        }
    }

    /// Waits until Windows wants more, then gives it what is waiting (or
    /// silence).
    fn feed(&mut self, queue: &Mutex<SoundQueue>) -> windows::core::Result<()> {
        // SAFETY: our own event and stream; the buffer is written within
        // the frames asked for, then released.
        unsafe {
            WaitForSingleObject(self.wants, 100);
            let room = self.frames - self.client.GetCurrentPadding()?;
            if room == 0 {
                return Ok(());
            }
            let data = self.render.GetBuffer(room)?;
            let out = std::slice::from_raw_parts_mut(data as *mut f32, room as usize * SOUND_CHANNELS);
            queue.lock().unwrap_or_else(|e| e.into_inner()).pull(out);
            self.render.ReleaseBuffer(room, 0)
        }
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        // SAFETY: stopping our own stream, closing our own event.
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.wants);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_devices_own_floats_become_48_khz_stereo() {
        // 44.1 kHz, six channels: a second of it is a second at 48 kHz.
        let mut c = Convert::new(6, 44_100);
        let input: Vec<f32> = (0..44_100).flat_map(|i| [0.5, -0.5, 0.0, 0.0, 0.0, i as f32 / 44_100.0]).collect();
        let mut out = Vec::new();
        for part in input.chunks(441 * 6) {
            c.push(part, &mut out);
        }
        let frames = out.len() / 2;
        assert!((47_990..=48_000).contains(&frames), "{frames} frames");
        assert!(out.chunks(2).all(|f| f == [0.5, -0.5]), "front left and right kept");
        // One channel goes to both.
        let mut mono = Convert::new(1, SOUND_RATE);
        let mut out = Vec::new();
        mono.push(&[0.25; 480], &mut out);
        mono.push(&[0.25; 480], &mut out);
        assert_eq!(out.len(), 2 * 959);
        assert!(out[2..].iter().all(|&s| s == 0.25));
    }

    /// Opens this computer's own speakers, playing silence, and captures
    /// them: needs a sound device, so run by hand with
    /// `cargo test -p otherdesk-platform -- --ignored sound_devices`.
    #[test]
    #[ignore]
    fn sound_devices_open() {
        let mut speakers = Speakers::new().unwrap();
        let mut loopback = Loopback::new().unwrap();
        speakers.play(&vec![0.0; crate::sound::sound_samples(200)]);
        let mut got = Vec::new();
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(500) {
            loopback.read(&mut got, Duration::from_millis(50)).unwrap();
        }
        eprintln!("captured {} samples in half a second", got.len());
    }
}
