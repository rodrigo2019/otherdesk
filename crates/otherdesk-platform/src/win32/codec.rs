//! H.264 through Media Foundation, the codecs that come with Windows: the
//! graphics chip's encoder when there is one (they run asynchronously),
//! Microsoft's software one otherwise, and Microsoft's decoder.

#![allow(unsafe_code)]

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_NOSOCKET,
    MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Base,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::clipboard::os_error;
use crate::screen::{Decoder, Encoder, Frame, bgra_to_nv12, nv12_to_bgra, video_size};
use crate::{PlatformError, Result};

const FPS: u32 = 60;
/// 100-nanosecond units, Media Foundation's clock.
const SECOND: i64 = 10_000_000;

fn fail(what: &str) -> impl Fn(windows::core::Error) -> PlatformError {
    move |e| os_error(what, e)
}

/// Media Foundation, started for as long as this lives.
struct Runtime;

impl Runtime {
    fn start() -> Result<Self> {
        // SAFETY: COM may already be set up on this thread, in either mode;
        // Media Foundation only needs it to be there.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(fail("starting Media Foundation"))?;
        }
        Ok(Runtime)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: balances the MFStartup in `start`.
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Codecs installed for `input` → `output`, best first.
fn find(category: GUID, flags: MFT_ENUM_FLAG, input: GUID, output: GUID) -> Vec<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: input };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: output };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: MFTEnumEx returns a CoTaskMem array of `count` activates we
    // take ownership of.
    unsafe {
        if MFTEnumEx(category, flags | MFT_ENUM_FLAG_SORTANDFILTER, Some(&input), Some(&output), &mut list, &mut count)
            .is_err()
            || list.is_null()
        {
            return Vec::new();
        }
        let found = (0..count as usize).filter_map(|i| list.add(i).read()).collect();
        CoTaskMemFree(Some(list.cast()));
        found
    }
}

fn video_type(subtype: GUID, width: u32, height: u32) -> windows::core::Result<IMFMediaType> {
    // SAFETY: setting attributes on a media type we just made.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        if width > 0 {
            t.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(width) << 32) | u64::from(height))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        }
        Ok(t)
    }
}

/// A sample holding `bytes`, stamped with `time`.
fn sample_of(bytes: &[u8], time: i64) -> windows::core::Result<IMFSample> {
    // SAFETY: the buffer is at least `bytes.len()` long while locked.
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(SECOND / i64::from(FPS))?;
        Ok(sample)
    }
}

fn bytes_of(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    // SAFETY: reads `len` bytes from the locked buffer.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let out = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(out)
    }
}

/// Asks a transform for one output; `None` when it needs more input.
/// `on_change` is called when the output format changed, before retrying.
fn take_output(
    mft: &IMFTransform,
    mut on_change: impl FnMut(&IMFTransform) -> windows::core::Result<()>,
) -> windows::core::Result<Option<IMFSample>> {
    loop {
        // SAFETY: the output buffer is filled in by us or by the transform,
        // and whatever sample ends up in it is released here.
        unsafe {
            let info = mft.GetOutputStreamInfo(0)?;
            let provides = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
                != 0;
            let ours = if provides {
                None
            } else {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
                Some(sample)
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(ours),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let result = mft.ProcessOutput(0, &mut out, &mut status);
            let sample = ManuallyDrop::take(&mut out[0].pSample);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            match result {
                Ok(()) => return Ok(sample),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => on_change(mft)?,
                Err(e) => return Err(e),
            }
        }
    }
}

pub(crate) struct MfEncoder {
    mft: IMFTransform,
    codec: Option<ICodecAPI>,
    /// Set for the graphics chip's encoders, which say when they want
    /// input and have output through events.
    events: Option<IMFMediaEventGenerator>,
    /// Inputs the asynchronous encoder asked for and hasn't had yet.
    wanted: u32,
    width: u32,
    height: u32,
    nv12: Vec<u8>,
    started: Instant,
    /// SPS and PPS, for decoders joining at a keyframe.
    header: Vec<u8>,
    _runtime: Runtime,
}

// SAFETY: Media Foundation transforms may be used from any thread, one at a
// time, which `&mut self` ensures.
unsafe impl Send for MfEncoder {}

impl MfEncoder {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let runtime = Runtime::start()?;
        let (width, height) = video_size(width, height, None);
        if width < 16 || height < 16 {
            return Err(PlatformError::Os(format!("a {width}x{height} screen is too small to share")));
        }
        let mut last_error = None;
        for flags in [MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SYNCMFT] {
            for activate in find(MFT_CATEGORY_VIDEO_ENCODER, flags, MFVideoFormat_NV12, MFVideoFormat_H264) {
                // SAFETY: activating a registered transform.
                let Ok(mft) = (unsafe { activate.ActivateObject::<IMFTransform>() }) else { continue };
                match Self::configure(&mft, width, height) {
                    Ok((codec, events)) => {
                        let header = sequence_header(&mft);
                        return Ok(MfEncoder {
                            mft,
                            codec,
                            events,
                            wanted: 0,
                            width,
                            height,
                            nv12: Vec::new(),
                            started: Instant::now(),
                            header,
                            _runtime: runtime,
                        });
                    }
                    Err(e) => last_error = Some(e),
                }
            }
        }
        Err(match last_error {
            Some(e) => os_error("starting the video encoder", e),
            None => PlatformError::Os("this computer has no H.264 video encoder".into()),
        })
    }

    #[allow(clippy::type_complexity)]
    fn configure(
        mft: &IMFTransform,
        width: u32,
        height: u32,
    ) -> windows::core::Result<(Option<ICodecAPI>, Option<IMFMediaEventGenerator>)> {
        // SAFETY: configuring a transform we own.
        unsafe {
            let mut events = None;
            if let Ok(attrs) = mft.GetAttributes()
                && attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
            {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                events = Some(mft.cast::<IMFMediaEventGenerator>()?);
            }
            // About 4 bits per 100 pixels a frame: 15 Mbit/s for 1080p.
            let bitrate = (u64::from(width) * u64::from(height) * u64::from(FPS) / 8).min(40_000_000) as u32;
            let codec = mft.cast::<ICodecAPI>().ok();
            if let Some(c) = &codec {
                // Not every encoder knows every setting; those it doesn't
                // keep their defaults.
                let _ = c.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = c.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate));
                let _ = c.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
                // A keyframe every 10 seconds, and whenever asked.
                let _ = c.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(FPS * 10));
            }
            let output = video_type(MFVideoFormat_H264, width, height)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            // Baseline has no B-frames, so nothing waits for later frames;
            // fall back to the encoder's choice if it won't do baseline.
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
            if mft.SetOutputType(0, &output, 0).is_err() {
                output.DeleteItem(&MF_MT_MPEG2_PROFILE)?;
                mft.SetOutputType(0, &output, 0)?;
            }
            mft.SetInputType(0, &video_type(MFVideoFormat_NV12, width, height)?, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok((codec, events))
        }
    }

    /// Handles the asynchronous encoder's events until there are none, or,
    /// with `until_input`, until it wants input.
    fn pump(&mut self, out: &mut Vec<u8>, block: bool) -> windows::core::Result<()> {
        let Some(events) = &self.events else { return Ok(()) };
        loop {
            // SAFETY: reading events from the transform's event queue.
            let event = unsafe {
                if block { events.GetEvent(Default::default()) } else { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) }
            };
            let event = match event {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e),
            };
            // SAFETY: reading an event's type.
            let kind = unsafe { event.GetType()? };
            if kind == METransformNeedInput.0 as u32 {
                self.wanted += 1;
                if block {
                    return Ok(());
                }
            } else if kind == METransformHaveOutput.0 as u32
                && let Some(sample) = take_output(&self.mft, |_| Ok(()))?
            {
                out.extend(bytes_of(&sample)?);
            }
        }
    }

    fn feed(&mut self, frame: &Frame, keyframe: bool) -> windows::core::Result<Vec<u8>> {
        let mut out = Vec::new();
        bgra_to_nv12(frame, self.width, self.height, &mut self.nv12);
        let time = i64::try_from(self.started.elapsed().as_nanos() / 100).unwrap_or(i64::MAX);
        let sample = sample_of(&self.nv12, time)?;
        if keyframe && let Some(c) = &self.codec {
            // SAFETY: a documented encoder setting.
            let _ = unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }
        if self.events.is_some() {
            self.pump(&mut out, false)?;
            while self.wanted == 0 {
                self.pump(&mut out, true)?;
            }
            self.wanted -= 1;
            // SAFETY: the encoder asked for this input.
            unsafe { self.mft.ProcessInput(0, &sample, 0)? };
            // The picture usually comes out within a few milliseconds; wait
            // for it a little rather than a whole frame.
            let until = Instant::now() + Duration::from_millis(40);
            while out.is_empty() && Instant::now() < until {
                self.pump(&mut out, false)?;
                if out.is_empty() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        } else {
            // SAFETY: a synchronous transform takes input until it has
            // output, which we then drain.
            unsafe {
                if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                    if e.code() != MF_E_NOTACCEPTING {
                        return Err(e);
                    }
                    self.drain(&mut out)?;
                    self.mft.ProcessInput(0, &sample, 0)?;
                }
            }
            self.drain(&mut out)?;
        }
        Ok(out)
    }

    fn drain(&mut self, out: &mut Vec<u8>) -> windows::core::Result<()> {
        while let Some(sample) = take_output(&self.mft, |_| Ok(()))? {
            out.extend(bytes_of(&sample)?);
        }
        Ok(())
    }

    fn with_header(&mut self, mut data: Vec<u8>) -> Vec<u8> {
        if self.header.is_empty() {
            self.header = sequence_header(&self.mft);
        }
        // Encoders differ in whether keyframes carry SPS and PPS; make sure
        // they do, so a decoder can start at any keyframe.
        if has_nal(&data, 5) && !has_nal(&data, 7) && !self.header.is_empty() {
            let mut with = self.header.clone();
            with.append(&mut data);
            return with;
        }
        data
    }
}

impl Encoder for MfEncoder {
    fn encode(&mut self, frame: &Frame, keyframe: bool) -> Result<Vec<u8>> {
        let data = self.feed(frame, keyframe).map_err(fail("encoding video"))?;
        Ok(self.with_header(data))
    }

    fn pending(&mut self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.pump(&mut out, false).map_err(fail("encoding video"))?;
        Ok(self.with_header(out))
    }
}

fn sequence_header(mft: &IMFTransform) -> Vec<u8> {
    // SAFETY: reads a blob attribute into a buffer of its size.
    unsafe {
        let Ok(t) = mft.GetOutputCurrentType(0) else { return Vec::new() };
        let Ok(len) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else { return Vec::new() };
        let mut buf = vec![0u8; len as usize];
        if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None).is_err() {
            return Vec::new();
        }
        buf
    }
}

/// Whether Annex B `data` has a NAL unit of type `kind` (5 is a keyframe
/// slice, 7 the SPS).
pub(crate) fn has_nal(data: &[u8], kind: u8) -> bool {
    data.windows(4).any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1F == kind)
}

pub(crate) struct MfDecoder {
    mft: IMFTransform,
    /// Rows per plane and bytes per row of the decoder's output.
    rows: u32,
    pitch: u32,
    _runtime: Runtime,
}

// SAFETY: as for `MfEncoder`.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    pub fn new() -> Result<Self> {
        let runtime = Runtime::start()?;
        let activate = find(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT, MFVideoFormat_H264, MFVideoFormat_NV12)
            .into_iter()
            .next()
            .ok_or_else(|| PlatformError::Os("this computer has no H.264 video decoder".into()))?;
        // SAFETY: activating and configuring a registered transform.
        unsafe {
            let mft: IMFTransform = activate.ActivateObject().map_err(fail("starting the video decoder"))?;
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            mft.SetInputType(0, &video_type(MFVideoFormat_H264, 0, 0).map_err(fail("starting the video decoder"))?, 0)
                .map_err(fail("starting the video decoder"))?;
            let mut decoder = MfDecoder { mft, rows: 0, pitch: 0, _runtime: runtime };
            decoder.pick_output().map_err(fail("starting the video decoder"))?;
            decoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(fail("starting the video decoder"))?;
            Ok(decoder)
        }
    }

    /// Chooses NV12 output, and learns its layout once the decoder knows
    /// the picture size.
    fn pick_output(&mut self) -> windows::core::Result<()> {
        // SAFETY: walks the decoder's output types.
        unsafe {
            for i in 0.. {
                let t = self.mft.GetOutputAvailableType(0, i)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.mft.SetOutputType(0, &t, 0)?;
                    let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                    self.rows = size as u32;
                    let width = (size >> 32) as u32;
                    self.pitch = t.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width);
                    return Ok(());
                }
            }
        }
        unreachable!("the loop returns or fails")
    }

    fn feed(&mut self, data: &[u8], width: u32, height: u32) -> windows::core::Result<Option<Frame>> {
        let sample = sample_of(data, 0)?;
        let mut last = None;
        // SAFETY: a synchronous transform, fed and drained in turn.
        unsafe {
            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(e);
                }
                last = self.drain(width, height)?.or(last);
                self.mft.ProcessInput(0, &sample, 0)?;
            }
        }
        Ok(self.drain(width, height)?.or(last))
    }

    fn drain(&mut self, width: u32, height: u32) -> windows::core::Result<Option<Frame>> {
        let mut last = None;
        loop {
            let mut changed = false;
            let sample = take_output(&self.mft, |_| {
                changed = true;
                Ok(())
            });
            if changed {
                self.pick_output()?;
            }
            let Some(sample) = sample? else { return Ok(last) };
            last = Some(self.to_frame(&sample, width, height)?);
        }
    }

    fn to_frame(&self, sample: &IMFSample, width: u32, height: u32) -> windows::core::Result<Frame> {
        // SAFETY: the locked buffer holds both NV12 planes at `pitch`.
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (width, height) = (width.min(self.pitch), height.min(self.rows));
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
                let mut ptr = std::ptr::null_mut();
                let mut pitch = 0i32;
                two_d.Lock2D(&mut ptr, &mut pitch)?;
                let pitch = pitch.unsigned_abs() as usize;
                let len = pitch * self.rows as usize * 3 / 2;
                let frame =
                    nv12_to_bgra(std::slice::from_raw_parts(ptr, len), pitch, self.rows as usize, width, height);
                two_d.Unlock2D()?;
                return Ok(frame);
            }
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let pitch = self.pitch as usize;
            let frame =
                nv12_to_bgra(std::slice::from_raw_parts(ptr, len as usize), pitch, self.rows as usize, width, height);
            buffer.Unlock()?;
            Ok(frame)
        }
    }
}

impl Decoder for MfDecoder {
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<Frame>> {
        self.feed(data, width, height).map_err(fail("decoding video"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture with something in it: a gradient with a square that moves.
    fn picture(width: u32, height: u32, step: u32) -> Frame {
        let mut f = Frame::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let i = (y * width + x) as usize * 4;
                let in_square = (x.wrapping_sub(step * 8) < 64) && (y.wrapping_sub(40) < 64);
                let v = if in_square { [20, 200, 240, 255] } else { [(x % 256) as u8, (y % 256) as u8, 128, 255] };
                f.bgra[i..i + 4].copy_from_slice(&v);
            }
        }
        f
    }

    #[test]
    fn video_comes_back_close_to_what_went_in() {
        let (w, h) = (640, 360);
        let mut enc = MfEncoder::new(w, h).unwrap();
        let mut dec = MfDecoder::new().unwrap();
        let mut shown = None;
        let mut started = false;
        for step in 0..30 {
            let frame = picture(w, h, step);
            let mut data = enc.encode(&frame, step == 0).unwrap();
            if data.is_empty() {
                data = enc.pending().unwrap();
            }
            if data.is_empty() {
                continue;
            }
            started |= has_nal(&data, 5);
            assert!(started, "the first data is a keyframe");
            if let Some(f) = dec.decode(&data, w, h).unwrap() {
                shown = Some((step, f));
            }
        }
        let (step, got) = shown.expect("the decoder showed something");
        assert_eq!((got.width, got.height), (w, h));
        let want = picture(w, h, step);
        let diff: u64 = want.bgra.iter().zip(&got.bgra).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        let mean = diff as f64 / want.bgra.len() as f64;
        assert!(mean < 12.0, "frame {step} differs by {mean:.1} per channel on average");
    }

    /// Times each step of the video at this computer's screen size. Run in
    /// release: `cargo test --release -p otherdesk-platform -- --ignored
    /// --nocapture video_timings`.
    #[test]
    #[ignore]
    fn video_timings() {
        use crate::screen::Capture;
        let mut capture = super::super::capture::DesktopCapture::new(None).unwrap();
        let mut grab = Duration::ZERO;
        for _ in 0..3 {
            let t = Instant::now();
            capture.next(Duration::from_millis(200)).unwrap();
            grab = t.elapsed();
        }
        let screen = capture.frame().unwrap().clone();
        let (w, h) = video_size(screen.width, screen.height, Some((1920, 1080)));
        let mut enc = MfEncoder::new(w, h).unwrap();
        let mut dec = MfDecoder::new().unwrap();
        let (mut to_nv12, mut encode, mut decode, mut to_bgra, mut bytes) = (vec![], vec![], vec![], vec![], 0);
        let mut nv12 = Vec::new();
        for step in 0..40u32 {
            // Move a band across the picture so every frame changes.
            let mut frame = screen.clone();
            let (sw, sh) = (screen.width as usize, screen.height as usize);
            let row = (step as usize * 37) % (sh - 64);
            for y in row..row + 64 {
                frame.bgra[y * sw * 4..(y * sw + 400) * 4].fill((step * 6) as u8);
            }
            let t = Instant::now();
            bgra_to_nv12(&frame, w, h, &mut nv12);
            to_nv12.push(t.elapsed());
            let t = Instant::now();
            let mut data = enc.encode(&frame, step == 0).unwrap();
            if data.is_empty() {
                data = enc.pending().unwrap();
            }
            encode.push(t.elapsed());
            bytes += data.len();
            if data.is_empty() {
                continue;
            }
            let t = Instant::now();
            let got = dec.decode(&data, w, h).unwrap();
            decode.push(t.elapsed());
            if got.is_some() {
                let t = Instant::now();
                let _ = nv12_to_bgra(&nv12, w as usize, h as usize, w, h);
                to_bgra.push(t.elapsed());
            }
        }
        let mid = |v: &mut Vec<Duration>| {
            v.sort();
            v.get(v.len() / 2).copied().unwrap_or_default()
        };
        println!(
            "{w}x{h}: capture {grab:?}, to NV12 {:?}, encode {:?} (incl. NV12), decode {:?} (incl. back to BGRA),              NV12 to BGRA {:?}; {} KB a frame",
            mid(&mut to_nv12),
            mid(&mut encode),
            mid(&mut decode),
            mid(&mut to_bgra),
            bytes / 40 / 1024
        );
    }
}
