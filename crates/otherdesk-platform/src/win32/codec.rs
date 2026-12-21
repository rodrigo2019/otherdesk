//! Video through Media Foundation, the codecs that come with Windows: the
//! graphics chip's encoders when there are (H.264, and HEVC and AV1 on
//! newer chips; they run asynchronously), Microsoft's software one for
//! H.264 otherwise, and the decoders Windows has (H.264 always, HEVC and
//! AV1 with their extensions from the Store).

#![allow(unsafe_code)]

mod events;
mod gpu;
mod probe;

pub(crate) use gpu::video_device;
pub use gpu::{GpuFrame, GpuMark};
use probe::{Backend, Choice, Key, Metrics, Work};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncSliceControlMode, CODECAPI_AVEncSliceControlSize,
    CODECAPI_AVEncVideoEncodeQP, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVEncVideoMaxQP, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMF2DBuffer2, IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    METransformHaveOutput, METransformNeedInput, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MF2DBuffer_LockFlags_Read, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_Quality, eAVEncH264VProfile_Base, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::clipboard::os_error;
use crate::screen::{
    Acceleration, Decoder, Encoder, Engine, Frame, Rate, VideoCodec, VideoFormat, VideoFrame, VideoOptions,
    bgra_to_nv12, bgra_to_nv12_pair, nv12_pair_to_bgra, nv12_to_bgra, video_size,
};
use crate::{PlatformError, Result};

const DEFAULT_FPS: u32 = 60;
/// 100-nanosecond units, Media Foundation's clock.
const SECOND: i64 = 10_000_000;
/// The coarsest quantizer H.264 and HEVC have (encoders map it for AV1).
const COARSEST: u8 = 51;

/// Carry the fraction of a 100 ns tick instead of losing it on every frame.
struct Clock {
    fps: u32,
    time: i64,
    remainder: i64,
}

#[derive(Clone, Copy)]
struct Stamp {
    time: i64,
    duration: i64,
}

impl Clock {
    fn new(fps: u32) -> Self {
        Self { fps: fps.clamp(1, 120), time: 0, remainder: 0 }
    }

    fn next(&mut self) -> Stamp {
        let ticks = self.remainder + SECOND;
        let stamp = Stamp { time: self.time, duration: ticks / i64::from(self.fps) };
        self.time += stamp.duration;
        self.remainder = ticks % i64::from(self.fps);
        stamp
    }
}

fn fail(what: &str) -> impl Fn(windows::core::Error) -> PlatformError {
    move |e| os_error(what, e)
}

/// Media Foundation, started for as long as this lives.
struct Runtime;

struct Apartment(bool);

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: thread-local guard balances only successful calls.
            unsafe { CoUninitialize() };
        }
    }
}

fn init_com() {
    thread_local! {
        // SAFETY: an existing STA is also usable; don't uninitialize it.
        static COM: Apartment = Apartment(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());
    }
    COM.with(|_| ());
}

impl Runtime {
    fn start() -> Result<Self> {
        init_com();
        // SAFETY: COM is initialized on this thread.
        unsafe {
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

fn subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
        // Not one of Media Foundation's (see `crate::lossless`): no
        // encoder or decoder is found for it.
        VideoCodec::Lossless => GUID::zeroed(),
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

/// The codecs this computer can decode.
pub(crate) fn decoders() -> Vec<VideoCodec> {
    let Ok(_runtime) = Runtime::start() else { return vec![VideoCodec::H264] };
    [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1]
        .into_iter()
        .filter(|&c| {
            !find(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT, subtype(c), MFVideoFormat_NV12).is_empty()
        })
        .collect()
}

fn video_type(subtype: GUID, width: u32, height: u32, fps: u32) -> windows::core::Result<IMFMediaType> {
    // SAFETY: setting attributes on a media type we just made.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        if width > 0 {
            t.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(width) << 32) | u64::from(height))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        }
        Ok(t)
    }
}

fn sample_of(bytes: &[u8], stamp: Stamp) -> windows::core::Result<IMFSample> {
    let len = u32::try_from(bytes.len()).map_err(|_| invalid_pair())?;
    // SAFETY: the buffer is at least `bytes.len()` long while locked.
    unsafe {
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(stamp.time)?;
        sample.SetSampleDuration(stamp.duration)?;
        Ok(sample)
    }
}

// A transform can return zero or several samples on any call. Keep
// their boundaries and pair the two streams before sending or displaying.
// Drivers without output timestamps use the declared no-B-frame order.
struct Timed<T> {
    time: Option<i64>,
    data: T,
}

type Samples = VecDeque<Timed<Vec<u8>>>;
const MAX_SKEW: usize = 3;

fn invalid_pair() -> windows::core::Error {
    windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG)
}

fn pair<T>(a: &mut VecDeque<Timed<T>>, b: &mut VecDeque<Timed<T>>) -> windows::core::Result<Option<(T, T)>> {
    let (Some(x), Some(y)) = (a.front(), b.front()) else { return Ok(None) };
    if let (Some(t), Some(u)) = (x.time, y.time)
        && t != u
    {
        return Err(invalid_pair());
    }
    Ok(Some((a.pop_front().unwrap().data, b.pop_front().unwrap().data)))
}

fn bytes_of(sample: &IMFSample, out: &mut Samples) -> windows::core::Result<()> {
    if out.len() >= MAX_SKEW {
        return Err(invalid_pair());
    }
    // SAFETY: reads `len` bytes from the locked buffer.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock()?;
        if !data.is_empty() {
            out.push_back(Timed { time: sample.GetSampleTime().ok(), data });
        }
        Ok(())
    }
}

/// Asks a transform for one output; `None` when it needs more input.
/// `on_change` is called when the output format changed, before retrying.
fn take_output(
    mft: &IMFTransform,
    mut on_change: impl FnMut(&IMFTransform) -> windows::core::Result<()>,
) -> windows::core::Result<Option<IMFSample>> {
    for _ in 0..4 {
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
    Err(MF_E_TRANSFORM_STREAM_CHANGE.into())
}

/// One video encoder, fed NV12.
struct MfEncoder {
    mft: IMFTransform,
    activation: IMFActivate,
    codec: VideoCodec,
    api: Option<ICodecAPI>,
    /// Set for the graphics chip's encoders, which say when they want
    /// input and have output through events.
    events: Option<events::Events>,
    /// Inputs the asynchronous encoder asked for and hasn't had yet.
    wanted: u32,
    pool: Option<gpu::Pool>,
    /// The parameter sets, for decoders joining at a keyframe.
    header: Vec<u8>,
    _runtime: Runtime,
}

// SAFETY: Media Foundation transforms may be used from any thread, one at a
// time, which `&mut self` ensures.
unsafe impl Send for MfEncoder {}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        // SAFETY: release the hardware session, including pending operations,
        // before the pool or the MF runtime goes away.
        unsafe {
            let _ = self.activation.ShutdownObject();
        }
    }
}

impl MfEncoder {
    fn new(key: Key, rate: Rate, backend: Backend) -> Result<Self> {
        let runtime = Runtime::start()?;
        let mut last_error = None;
        let codec = key.format.codec;
        let flags = if backend == Backend::Software { MFT_ENUM_FLAG_SYNCMFT } else { MFT_ENUM_FLAG_HARDWARE };
        for activate in find(MFT_CATEGORY_VIDEO_ENCODER, flags, MFVideoFormat_NV12, subtype(codec)) {
            // SAFETY: activating a registered transform.
            let Ok(mft) = (unsafe { activate.ActivateObject::<IMFTransform>() }) else { continue };
            match Self::configure(&mft, key, rate, backend) {
                Ok((api, events, pool)) => {
                    let header = sequence_header(&mft);
                    return Ok(MfEncoder {
                        mft,
                        activation: activate,
                        codec,
                        api,
                        events,
                        wanted: 0,
                        pool,
                        header,
                        _runtime: runtime,
                    });
                }
                Err(e) => {
                    // SAFETY: this activation failed before any input.
                    unsafe {
                        let _ = activate.ShutdownObject();
                    }
                    last_error = Some(e);
                }
            }
        }
        Err(match last_error {
            Some(e) => os_error("starting the video encoder", e),
            None => PlatformError::Os(format!("this computer has no {codec:?} video encoder")),
        })
    }

    #[allow(clippy::type_complexity)]
    fn configure(
        mft: &IMFTransform,
        key: Key,
        rate: Rate,
        backend: Backend,
    ) -> windows::core::Result<(Option<ICodecAPI>, Option<events::Events>, Option<gpu::Pool>)> {
        let Key { width, height, fps, format, .. } = key;
        let codec = format.codec;
        // SAFETY: configuring a transform we own.
        unsafe {
            let mut events = None;
            if let Ok(attrs) = mft.GetAttributes()
                && attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
            {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                events = Some(events::Events::new(mft.cast::<IMFMediaEventGenerator>()?)?);
            }
            let manager = (backend == Backend::Texture).then(|| gpu::Manager::attach(mft)).transpose()?;
            // What the output type says it averages; with a fixed quantizer
            // only a hint, sized for a busy screen.
            let bitrate = match rate {
                Rate::Bitrate(b) => b,
                Rate::Quality { .. } => (u64::from(width) * u64::from(height) * u64::from(fps)).min(500_000_000) as u32,
            };
            let api = mft.cast::<ICodecAPI>().ok();
            if let Some(c) = &api {
                // Not every encoder knows every setting; those it doesn't
                // keep their defaults.
                let _ = c.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                match rate {
                    Rate::Quality { qp } => {
                        let _ = c.SetValue(
                            &CODECAPI_AVEncCommonRateControlMode,
                            &VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32),
                        );
                        let _ = c.SetValue(&CODECAPI_AVEncVideoEncodeQP, &VARIANT::from(u64::from(qp)));
                    }
                    Rate::Bitrate(b) => {
                        let _ = c.SetValue(
                            &CODECAPI_AVEncCommonRateControlMode,
                            &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                        );
                        let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(b));
                    }
                }
                let _ = c.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
                // Keyframes only when asked: the stream is never lossy, and
                // a watcher asks whenever it needs one. Over a megabyte for
                // a screen of text, one unasked for stalls motion for about
                // 100 ms. An encoder that won't go that long keeps one
                // every 10 seconds.
                if c.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps * 3600)).is_err() {
                    let _ = c.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps * 10));
                }
                // Slices of a few rows of blocks each, so the decoder can
                // work on a picture with all its threads at once. (Not for
                // HEVC, whose encoders then refuse the output type.)
                if codec == VideoCodec::H264 {
                    let rows = height.div_ceil(16);
                    let _ = c.SetValue(&CODECAPI_AVEncSliceControlMode, &VARIANT::from(2u32));
                    let _ = c.SetValue(&CODECAPI_AVEncSliceControlSize, &VARIANT::from(rows.div_ceil(8).max(1)));
                }
            }
            let output = video_type(subtype(codec), width, height, fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            // No B-frames, so nothing waits for later pictures. For H.264
            // High profile if the encoder does it (CABAC and 8×8 blocks
            // keep text sharper for the same data), down to Baseline.
            let profiles: &[u32] = match codec {
                VideoCodec::H264 => &[
                    eAVEncH264VProfile_High.0 as u32,
                    eAVEncH264VProfile_Main.0 as u32,
                    eAVEncH264VProfile_Base.0 as u32,
                ],
                VideoCodec::Hevc => &[eAVEncH265VProfile_Main_420_8.0 as u32],
                VideoCodec::Av1 | VideoCodec::Lossless => &[],
            };
            let set_output = || -> windows::core::Result<()> {
                for &p in profiles {
                    output.SetUINT32(&MF_MT_MPEG2_PROFILE, p)?;
                    if mft.SetOutputType(0, &output, 0).is_ok() {
                        return Ok(());
                    }
                }
                let _ = output.DeleteItem(&MF_MT_MPEG2_PROFILE);
                mft.SetOutputType(0, &output, 0)
            };
            // An encoder may take the long keyframe interval as a setting
            // and only refuse it with the output type.
            if let Err(e) = set_output() {
                let Some(c) = &api else { return Err(e) };
                if c.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps * 10)).is_err() {
                    return Err(e);
                }
                set_output()?;
            }
            let input = video_type(MFVideoFormat_NV12, width, height, fps)?;
            mft.SetInputType(0, &input, 0)?;
            let pool = manager.map(|manager| gpu::Pool::new(manager, &input, width, height)).transpose()?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok((api, events, pool))
        }
    }

    /// Sets the quantizer of the pictures from now on (with a fixed one),
    /// or the coarsest it may use (with a bitrate).
    fn quantizer(&mut self, rate: Rate, qp: u8) -> bool {
        let Some(c) = &self.api else { return false };
        // SAFETY: documented encoder settings, which some encoders refuse.
        unsafe {
            match rate {
                Rate::Quality { .. } => c.SetValue(&CODECAPI_AVEncVideoEncodeQP, &VARIANT::from(u64::from(qp))),
                Rate::Bitrate(_) => c.SetValue(&CODECAPI_AVEncVideoMaxQP, &VARIANT::from(u32::from(qp))),
            }
            .is_ok()
        }
    }

    /// Never block in GetEvent: a removed device can stop sending events.
    fn pump(&mut self, out: &mut Samples, mut wait: Duration) -> windows::core::Result<()> {
        let Some(events) = &self.events else { return Ok(()) };
        for _ in 0..64 {
            let Some(kind) = events.next(wait)? else { return Ok(()) };
            wait = Duration::ZERO;
            if kind == METransformNeedInput.0 as u32 {
                self.wanted += 1;
            } else if kind == METransformHaveOutput.0 as u32
                && let Some(sample) = take_output(&self.mft, |_| Ok(()))?
            {
                bytes_of(&sample, out)?;
            }
        }
        Err(windows::core::Error::new(MF_E_NOTACCEPTING, "64 unconsumed encoder events"))
    }

    /// Hands the encoder a picture; a synchronous one encodes it into `out`
    /// right away.
    fn submit(
        &mut self,
        nv12: &[u8],
        texture: Option<&GpuFrame>,
        keyframe: bool,
        stamp: Stamp,
        out: &mut Samples,
        deadline: Option<Instant>,
    ) -> windows::core::Result<()> {
        if self.events.is_some() {
            self.pump(out, Duration::ZERO)?;
            let timeout = Instant::now() + Duration::from_millis(80);
            let until = deadline.map_or(timeout, |d| d.min(timeout));
            while self.wanted == 0 {
                if Instant::now() >= until {
                    let reason = if until < timeout {
                        "probe deadline waiting for METransformNeedInput"
                    } else {
                        "80 ms waiting for METransformNeedInput"
                    };
                    return Err(windows::core::Error::new(MF_E_NOTACCEPTING, reason));
                }
                self.pump(out, until.saturating_duration_since(Instant::now()))?;
            }
        }
        // Let the MFT return its previous surface before reserving another.
        let sample = match &self.pool {
            Some(pool) => pool
                .input(nv12, texture, stamp)
                .map_err(|e| windows::core::Error::new(e.code(), format!("preparing the NV12 sample: {e}")))?,
            None => sample_of(nv12, stamp)?,
        };
        if keyframe && let Some(c) = &self.api {
            // SAFETY: a documented encoder setting.
            let _ = unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }
        if self.events.is_some() {
            self.wanted -= 1;
            // SAFETY: the encoder asked for this input.
            unsafe { self.mft.ProcessInput(0, &sample, 0) }
                .map_err(|e| windows::core::Error::new(e.code(), format!("asynchronous ProcessInput: {e}")))?;
        } else {
            // SAFETY: a synchronous transform takes input until it has
            // output, which we then drain.
            unsafe {
                if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                    if e.code() != MF_E_NOTACCEPTING {
                        return Err(e);
                    }
                    self.drain(out)?;
                    self.mft.ProcessInput(0, &sample, 0)?;
                }
            }
            self.drain(out)?;
        }
        Ok(())
    }

    /// Waits until `until` for an asynchronous encoder to add to `out`,
    /// if it hasn't since `had` bytes.
    fn collect(&mut self, out: &mut Samples, had: usize, until: Instant) -> windows::core::Result<()> {
        if self.events.is_none() {
            return Ok(());
        }
        loop {
            let wait = if out.len() > had { Duration::ZERO } else { until.saturating_duration_since(Instant::now()) };
            self.pump(out, wait)?;
            if out.len() > had || Instant::now() >= until {
                return Ok(());
            }
        }
    }

    fn drain(&mut self, out: &mut Samples) -> windows::core::Result<()> {
        while let Some(sample) = take_output(&self.mft, |_| Ok(()))? {
            bytes_of(&sample, out)?;
        }
        Ok(())
    }

    fn with_header(&mut self, mut data: Vec<u8>) -> Vec<u8> {
        if self.codec == VideoCodec::Av1 {
            // Its keyframes carry the sequence header themselves.
            return data;
        }
        if self.header.is_empty() {
            self.header = sequence_header(&self.mft);
        }
        // Encoders differ in whether keyframes carry the parameter sets;
        // make sure they do, so a decoder can start at any keyframe.
        if is_keyframe(&data, self.codec) && !has_parameters(&data, self.codec) && !self.header.is_empty() {
            let mut with = self.header.clone();
            with.append(&mut data);
            return with;
        }
        data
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

/// The types of the NAL units in Annex B `data` (H.264 or HEVC).
fn nal_types(data: &[u8], codec: VideoCodec) -> impl Iterator<Item = u8> + '_ {
    data.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(move |w| match codec {
        VideoCodec::Hevc => (w[3] >> 1) & 0x3F,
        _ => w[3] & 0x1F,
    })
}

/// Whether `data` has a picture that decodes on its own.
pub(crate) fn is_keyframe(data: &[u8], codec: VideoCodec) -> bool {
    match codec {
        VideoCodec::H264 => nal_types(data, codec).any(|t| t == 5),
        VideoCodec::Hevc => nal_types(data, codec).any(|t| (16..=21).contains(&t)),
        VideoCodec::Av1 | VideoCodec::Lossless => true,
    }
}

fn has_parameters(data: &[u8], codec: VideoCodec) -> bool {
    match codec {
        VideoCodec::H264 => nal_types(data, codec).any(|t| t == 7),
        VideoCodec::Hevc => nal_types(data, codec).any(|t| t == 32),
        VideoCodec::Av1 | VideoCodec::Lossless => true,
    }
}

/// Encodes screens as [`VideoOptions`] say: with one encoder, or two for
/// full color (see [`bgra_to_nv12_pair`]).
pub(crate) struct MfVideoEncoder {
    // Empty while replacing a failed session. Some drivers allow only one.
    main: Option<MfEncoder>,
    aux: Option<MfEncoder>,
    options: VideoOptions,
    key: Key,
    backend: Backend,
    // Only Auto instances hold the exact decision they used or published.
    preference: Option<Arc<Choice>>,
    clock: Clock,
    conversion: Option<Duration>,
    produced: bool,
    restarted: bool,
    waiting: VecDeque<Instant>,
    nv12: Vec<u8>,
    nv12_aux: Vec<u8>,
    /// What each made and isn't sent yet: a pair goes out together.
    out: Samples,
    out_aux: Samples,
    resync: bool,
    /// When a stalled hardware session was last replaced by a new one of
    /// the same kind.
    reopened: Option<Instant>,
}

/// A hardware session that stalls is replaced by a new one of the same
/// kind, unless the last was replaced this recently: then by the next
/// slower kind. A driver can hold an encoder up once, with its clocks
/// down or the computer busy, and software is several times slower on a
/// screen of text and stays at most at 60 fps.
const REOPEN_AFTER: Duration = Duration::from_secs(60);

impl MfVideoEncoder {
    pub fn new(width: u32, height: u32, options: &VideoOptions) -> Result<Self> {
        Self::with(width, height, options, Acceleration::Auto, DEFAULT_FPS)
    }

    pub fn with(width: u32, height: u32, options: &VideoOptions, acceleration: Acceleration, fps: u32) -> Result<Self> {
        let (width, height) = video_size(width, height, None);
        if width < 16 || height < 16 || width > 16384 || height > 16384 {
            return Err(PlatformError::Os(format!("unsupported video size: {width}x{height}")));
        }
        let key = Key {
            format: options.format,
            width,
            height,
            fps: fps.clamp(1, 120),
            work: Work::Encode { quality: matches!(options.rate, Rate::Quality { .. }) },
        };
        if acceleration == Acceleration::Disabled {
            return Self::open(key, options, Backend::Software);
        }
        if let Some(choice) = key.preference() {
            if choice.metrics.held <= MAX_SKEW
                && let Ok(mut instance) = Self::open(key, options, choice.backend)
            {
                instance.preference = Some(choice);
                return Ok(instance);
            }
            choice.invalidate();
        }
        // Never leak synthetic pictures, references or delayed events into
        // the real stream. Reopen the winning backend with a clean clock.
        let probe = |backends: &[Backend]| {
            let start = Instant::now();
            backends
                .iter()
                .copied()
                .filter(|&b| b != Backend::Software || key.format.codec == VideoCodec::H264)
                .filter_map(|backend| {
                    let until = probe::window(start, Instant::now(), backend)?;
                    let result = Self::open(key, options, backend)
                        .and_then(|mut candidate| candidate.measure(until).map_err(fail("probing video encoder")));
                    #[cfg(test)]
                    eprintln!(
                        "{:?}@{} probe {backend:?} elapsed={:?} result={:?}",
                        key.format.codec,
                        key.fps,
                        start.elapsed(),
                        result.as_ref().map(|m| (m.count, m.held, (m.count > 0).then(|| m.p95())))
                    );
                    let metrics = result.ok()?;
                    Some(Choice { backend, metrics })
                })
                .collect::<Vec<_>>()
        };
        let mut candidates = probe(&[Backend::Texture, Backend::HardwareMemory, Backend::Software]);
        // A GPU at rest can take longer than its window to ask for the first
        // pictures. Software would then win by default, and a stream that
        // opens on it stays at most at 60 fps: give hardware a second look,
        // its clocks now up.
        if candidates.iter().all(|c| c.backend == Backend::Software) {
            candidates.extend(probe(&[Backend::Texture, Backend::HardwareMemory]));
        }
        for Choice { backend, metrics } in probe::rank(key.fps, candidates.into_iter()) {
            if let Ok(mut instance) = Self::open(key, options, backend) {
                instance.preference = key.remember_encoder(backend, metrics);
                return Ok(instance);
            }
        }
        if key.format.codec != VideoCodec::H264 {
            return Err(PlatformError::Unsupported);
        }
        let mut instance = Self::open(key, options, Backend::Software)?;
        instance.preference = key.remember_encoder(Backend::Software, Metrics::default());
        Ok(instance)
    }

    fn open(key: Key, options: &VideoOptions, backend: Backend) -> Result<Self> {
        // Never fall back independently on the two halves of full chroma.
        let main = MfEncoder::new(key, options.rate, backend)?;
        let aux = key.format.full_chroma.then(|| MfEncoder::new(key, options.rate, backend)).transpose()?;
        Ok(MfVideoEncoder {
            main: Some(main),
            aux,
            options: *options,
            key,
            backend,
            preference: None,
            clock: Clock::new(key.fps),
            conversion: None,
            produced: false,
            restarted: false,
            waiting: VecDeque::new(),
            nv12: Vec::new(),
            nv12_aux: Vec::new(),
            out: Samples::new(),
            out_aux: Samples::new(),
            resync: false,
            reopened: None,
        })
    }

    fn measure(&mut self, until: Instant) -> windows::core::Result<Metrics> {
        let mut metrics = Metrics::default();
        let w = self.key.width as usize;
        let pixels = w * self.key.height as usize;
        self.nv12.resize(pixels * 3 / 2, 128);
        if self.aux.is_some() {
            self.nv12_aux.resize(self.nv12.len(), 128);
        }
        let mut warm = false;
        for i in 0..12 {
            if Instant::now() >= until || metrics.done() {
                break;
            }
            let y = i * self.key.height as usize / 16;
            self.nv12[y * w..(y + 4) * w].fill(40 + i as u8 * 12);
            let start = self.waiting.front().copied().unwrap_or_else(Instant::now);
            let output = self.submit_before(None, i == 0, Some(until))?;
            // Pair output with its submission, not the most recent call.
            // Count startup retention, but not one-time keyframe cost.
            metrics.record(start.elapsed(), self.waiting.len(), warm && !output.is_empty());
            warm |= !output.is_empty();
        }
        Ok(metrics)
    }

    /// What is ready to send: the picture, or both halves of it.
    fn ready(&mut self) -> windows::core::Result<Vec<u8>> {
        let encoder = self.main.as_mut().ok_or(MF_E_NOTACCEPTING)?;
        let Some(aux) = &mut self.aux else {
            return Ok(self.out.pop_front().map(|p| encoder.with_header(p.data)).unwrap_or_default());
        };
        let Some((main, second)) = pair(&mut self.out, &mut self.out_aux)? else {
            return Ok(Vec::new());
        };
        let main = encoder.with_header(main);
        let second = aux.with_header(second);
        let mut data = Vec::with_capacity(4 + main.len() + second.len());
        data.extend_from_slice(&(main.len() as u32).to_be_bytes());
        data.extend(main);
        data.extend(second);
        Ok(data)
    }

    fn submit(&mut self, texture: Option<&GpuFrame>, keyframe: bool) -> windows::core::Result<Vec<u8>> {
        self.submit_before(texture, keyframe, None)
    }

    fn submit_before(
        &mut self,
        texture: Option<&GpuFrame>,
        keyframe: bool,
        deadline: Option<Instant>,
    ) -> windows::core::Result<Vec<u8>> {
        // Both are given their picture before waiting for either, so a
        // graphics chip encodes them at once.
        let had = (self.out.len(), self.out_aux.len());
        let stamp = self.clock.next();
        self.waiting.push_back(Instant::now());
        let keyframe = keyframe || self.resync;
        self.resync = false;
        let main = self.main.as_mut().ok_or(MF_E_NOTACCEPTING)?;
        main.submit(&self.nv12, texture, keyframe, stamp, &mut self.out, deadline)?;
        if let Some(aux) = &mut self.aux {
            aux.submit(&self.nv12_aux, None, keyframe, stamp, &mut self.out_aux, deadline)?;
        }
        // The picture usually comes out within a few milliseconds; wait
        // for it a little rather than a whole frame.
        let wait = if self.produced { 1000u64.div_ceil(self.key.fps.into()).min(40) } else { 40 };
        let timeout = Instant::now() + Duration::from_millis(wait);
        let until = deadline.map_or(timeout, |d| d.min(timeout));
        main.collect(&mut self.out, had.0, until)?;
        if let Some(aux) = &mut self.aux {
            aux.collect(&mut self.out_aux, had.1, until)?;
        }
        self.collect_ready()
    }

    fn collect_ready(&mut self) -> windows::core::Result<Vec<u8>> {
        let data = self.ready()?;
        if !data.is_empty() {
            self.produced = true;
            self.waiting.pop_front();
        }
        if self.waiting.len() > MAX_SKEW {
            return Err(windows::core::Error::new(MF_E_NOTACCEPTING, "too many outstanding video samples"));
        }
        if self.waiting.front().is_some_and(|t| t.elapsed() > probe::BUDGET) {
            return Err(windows::core::Error::new(MF_E_NOTACCEPTING, "250 ms without the oldest video sample"));
        }
        Ok(data)
    }

    fn convert(&mut self, frame: &Frame) {
        let (w, h) = (self.key.width, self.key.height);
        match &self.aux {
            None => bgra_to_nv12(frame, w, h, &mut self.nv12),
            Some(_) => bgra_to_nv12_pair(frame, w, h, &mut self.nv12, &mut self.nv12_aux),
        }
    }

    fn restart(&mut self, open: impl FnOnce(&Self) -> Result<Self>) -> Result<()> {
        // Drop *both* transforms, event queues and surface pools before
        // activating another MFT. The driver may limit concurrent sessions.
        self.main = None;
        self.aux = None;
        self.produced = false;
        let mut next = open(self)?;
        // Discard outstanding packets and references together. The core
        // discards their matching metadata when it observes take_restart.
        next.nv12 = std::mem::take(&mut self.nv12);
        next.nv12_aux = std::mem::take(&mut self.nv12_aux);
        next.conversion = self.conversion;
        next.restarted = true;
        next.resync = true;
        *self = next;
        Ok(())
    }

    fn encode_input(&mut self, texture: Option<&GpuFrame>, keyframe: bool) -> Result<Vec<u8>> {
        let direct = texture.filter(|_| self.accepts_texture());
        if let Some(frame) = texture
            && direct.is_none()
        {
            let start = Instant::now();
            let (w, h) = (self.key.width, self.key.height);
            if self.aux.is_none()
                && (frame.width, frame.height) == (w, h)
                && frame.desc().is_ok_and(|d| d.Format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12)
            {
                // Hardware-memory and software MFTs can both take the same
                // NV12 planes. Avoid a lossy round trip via RGB.
                self.nv12.clear();
                frame
                    .read(|p| {
                        for start in [0, p.chroma_row] {
                            let rows = if start == 0 { h } else { h / 2 };
                            for row in p.data[start * p.pitch..].chunks_exact(p.pitch).take(rows as usize) {
                                self.nv12.extend_from_slice(&row[..w as usize]);
                            }
                        }
                    })
                    .map_err(fail("reading captured NV12"))?;
            } else {
                self.convert(&frame.to_cpu()?);
            }
            self.conversion = Some(start.elapsed());
        }
        match self.submit(direct, keyframe) {
            Ok(output) => Ok(output),
            Err(e) => {
                #[cfg(test)]
                eprintln!(
                    "{:?} submit failed: {e}, outstanding={}, oldest={:?}",
                    self.backend,
                    self.waiting.len(),
                    self.waiting.front().map(Instant::elapsed)
                );
                let replace = self.preference.take().is_some_and(|choice| choice.invalidate());
                if self.backend == Backend::Software {
                    return Err(fail("encoding video")(e));
                }
                // A replacement must begin with a keyframe, and never change
                // the negotiated wire format. Otherwise let the core renegotiate.
                let (backend, reopened) = (self.backend, self.reopened);
                let again = reopened.is_none_or(|t| t.elapsed() >= REOPEN_AFTER);
                self.restart(|old| {
                    if again && let Ok(next) = Self::open(old.key, &old.options, old.backend) {
                        return Ok(next);
                    }
                    if old.backend == Backend::Texture
                        && let Ok(next) = Self::open(old.key, &old.options, Backend::HardwareMemory)
                    {
                        return Ok(next);
                    }
                    if old.key.format.codec == VideoCodec::H264 {
                        return Self::open(old.key, &old.options, Backend::Software);
                    }
                    Err(fail("encoding video")(e))
                })?;
                self.reopened = if self.backend == backend { Some(Instant::now()) } else { reopened };
                let data = self.encode_input(texture, keyframe)?;
                if replace {
                    self.preference = self.key.remember_encoder(self.backend, Metrics::default());
                }
                Ok(data)
            }
        }
    }
}

impl Encoder for MfVideoEncoder {
    fn take_restart(&mut self) -> bool {
        std::mem::take(&mut self.restarted)
    }

    fn accepts_texture(&self) -> bool {
        self.main.is_some() && self.backend == Backend::Texture && self.aux.is_none()
    }

    fn engine(&self) -> Engine {
        if self.backend == Backend::Software {
            Engine::Software
        } else if !self.produced {
            Engine::Unknown
        } else {
            Engine::Hardware
        }
    }

    fn conversion_time(&self) -> Option<Duration> {
        self.conversion
    }

    fn encode_video(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<u8>> {
        match frame {
            VideoFrame::Cpu(f) => self.encode(f, keyframe),
            VideoFrame::Gpu(f) => {
                self.conversion = None;
                self.encode_input(Some(f), keyframe)
            }
        }
    }

    fn encode(&mut self, frame: &Frame, keyframe: bool) -> Result<Vec<u8>> {
        let start = Instant::now();
        self.convert(frame);
        self.conversion = Some(start.elapsed());
        self.encode_input(None, keyframe)
    }

    fn pending(&mut self) -> Result<Vec<u8>> {
        let result = (|| {
            self.main.as_mut().ok_or(MF_E_NOTACCEPTING)?.pump(&mut self.out, Duration::ZERO)?;
            if let Some(aux) = &mut self.aux {
                aux.pump(&mut self.out_aux, Duration::ZERO)?;
            }
            self.collect_ready()
        })();
        if result.is_err()
            && let Some(choice) = self.preference.take()
        {
            choice.invalidate();
        }
        result.map_err(fail("encoding video"))
    }

    fn sharpen(&mut self, still: bool) {
        let rate = self.options.rate;
        let qp = match (still, rate) {
            (true, _) => self.options.still_qp,
            (false, Rate::Quality { qp }) => qp,
            (false, Rate::Bitrate(_)) => COARSEST,
        };
        if let Some(main) = &mut self.main {
            main.quantizer(rate, qp);
        }
        if let Some(aux) = &mut self.aux {
            aux.quantizer(rate, qp);
        }
    }

    fn set_qp(&mut self, qp: u8) -> bool {
        let rate = self.options.rate;
        let Rate::Quality { .. } = rate else {
            return false;
        };
        let main = self.main.as_mut().is_some_and(|main| main.quantizer(rate, qp));
        let aux = self.aux.as_mut().is_none_or(|aux| aux.quantizer(rate, qp));
        main && aux
    }

    fn format(&self) -> VideoFormat {
        self.options.format
    }
}

/// A decoded picture in NV12, as the decoder left it.
struct Nv12<'a> {
    time: Option<i64>,
    data: &'a [u8],
    /// Bytes per row.
    pitch: usize,
    /// The row the chroma starts at (the luma's rows, padding included).
    chroma_row: usize,
}

/// Sets a decoder's output to NV12: the rows per plane and bytes per row.
fn nv12_output(mft: &IMFTransform) -> windows::core::Result<(u32, u32)> {
    // SAFETY: walks the decoder's output types.
    unsafe {
        for i in 0.. {
            let t = mft.GetOutputAvailableType(0, i)?;
            if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                mft.SetOutputType(0, &t, 0)?;
                let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                let width = (size >> 32) as u32;
                return Ok((size as u32, t.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width)));
            }
        }
    }
    unreachable!("the loop returns or fails")
}

/// One video decoder, giving NV12.
struct MfDecoder {
    mft: IMFTransform,
    /// Rows per plane and bytes per row of the decoder's output.
    rows: u32,
    pitch: u32,
    clock: Clock,
    manager: Option<gpu::Manager>,
    runtime: Arc<Runtime>,
    size: (u32, u32),
}

// SAFETY: as for `MfEncoder`.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    /// A decoder for `width` by `height` pictures (HEVC and AV1 decoders
    /// want to know).
    fn new(key: Key, texture: bool) -> Result<Self> {
        let runtime = Arc::new(Runtime::start()?);
        let codec = key.format.codec;
        let mut error = PlatformError::Os(format!("this computer has no {codec:?} video decoder"));
        for activate in find(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT, subtype(codec), MFVideoFormat_NV12) {
            match Self::configure(&activate, runtime.clone(), key, texture) {
                Ok(d) => return Ok(d),
                Err(e) => error = os_error("starting the video decoder", e),
            }
        }
        Err(error)
    }

    fn configure(
        activate: &IMFActivate,
        runtime: Arc<Runtime>,
        key: Key,
        texture: bool,
    ) -> windows::core::Result<Self> {
        // SAFETY: activating and configuring a registered transform.
        unsafe {
            let mft: IMFTransform = activate.ActivateObject()?;
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let manager = texture.then(|| gpu::Manager::attach(&mft)).transpose()?;
            let input = video_type(subtype(key.format.codec), key.width, key.height, key.fps)?;
            mft.SetInputType(0, &input, 0)?;
            let (rows, pitch) = nv12_output(&mft)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self { mft, rows, pitch, clock: Clock::new(key.fps), manager, runtime, size: (key.width, key.height) })
        }
    }

    /// Decodes `data`, handing each picture it completes to `each`; what
    /// it made of the last one.
    fn decode<R>(
        &mut self,
        data: &[u8],
        mut each: impl FnMut(&Self, &IMFSample) -> windows::core::Result<R>,
    ) -> windows::core::Result<Option<R>> {
        let sample = sample_of(data, self.clock.next())?;
        let mut last = None;
        // SAFETY: a synchronous transform, fed and drained in turn.
        unsafe {
            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(e);
                }
                last = self.drain(&mut each)?.or(last);
                self.mft.ProcessInput(0, &sample, 0)?;
            }
        }
        Ok(self.drain(&mut each)?.or(last))
    }

    fn drain<R>(
        &mut self,
        each: &mut impl FnMut(&Self, &IMFSample) -> windows::core::Result<R>,
    ) -> windows::core::Result<Option<R>> {
        let mut last = None;
        loop {
            // The output's size changes once the decoder has seen the
            // stream: set the new one before taking the picture.
            let mut layout = None;
            let sample = take_output(&self.mft, |mft| {
                layout = Some(nv12_output(mft)?);
                Ok(())
            });
            if let Some(l) = layout {
                (self.rows, self.pitch) = l;
            }
            let Some(sample) = sample? else { return Ok(last) };
            last = Some(each(self, &sample)?);
        }
    }

    fn open<R>(&self, sample: &IMFSample, each: impl FnOnce(Nv12) -> R) -> windows::core::Result<R> {
        // SAFETY: the locked buffer holds both NV12 planes at `pitch`.
        unsafe {
            let time = sample.GetSampleTime().ok();
            let (w, h) = self.size;
            if self.manager.is_some() {
                return GpuFrame::decoded(sample, &self.runtime, w, h)?.read(|p| each(Nv12 { time, ..p }));
            }
            let buffer = sample.ConvertToContiguousBuffer()?;
            let rows = self.rows as usize;
            let read = |ptr: *mut u8, len: u32, pitch: usize| {
                if ptr.is_null()
                    || rows < h as usize
                    || pitch < w as usize
                    || !rows.is_multiple_of(2)
                    || pitch.checked_mul(rows + rows / 2).is_none_or(|n| n > len as usize)
                {
                    return Err(invalid_pair());
                }
                let data = std::slice::from_raw_parts(ptr, pitch * (rows + rows / 2));
                Ok(each(Nv12 { time, data, pitch, chroma_row: rows }))
            };
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer2>() {
                let mut start = std::ptr::null_mut();
                let mut pitch = 0i32;
                two_d.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut ptr, &mut pitch, &mut start, &mut len)?;
                let r = if ptr == start && pitch > 0 { read(ptr, len, pitch as usize) } else { Err(invalid_pair()) };
                two_d.Unlock2D()?;
                return r;
            }
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let r = read(ptr, len, self.pitch as usize);
            buffer.Unlock()?;
            r
        }
    }
}

#[derive(Default)]
struct Plane {
    bytes: Vec<u8>,
    pitch: usize,
    row: usize,
}

#[derive(Default)]
struct Planes {
    queue: VecDeque<Timed<Plane>>,
    spare: Plane,
    overflow: bool,
}

impl Planes {
    fn push(&mut self, p: Nv12) {
        if self.queue.len() >= MAX_SKEW {
            self.overflow = true;
            return;
        }
        let mut data = std::mem::take(&mut self.spare);
        data.bytes.clear();
        data.bytes.extend_from_slice(p.data);
        data.pitch = p.pitch;
        data.row = p.chroma_row;
        self.queue.push_back(Timed { time: p.time, data });
    }
}

/// A single persistent worker for the second stream. Return the input
/// buffer and the plane queue to their owner before the next submission.
struct ColorWorker {
    input: std::sync::mpsc::SyncSender<(Vec<u8>, Planes)>,
    output: std::sync::mpsc::Receiver<windows::core::Result<(Vec<u8>, Planes)>>,
    bytes: Vec<u8>,
}

impl ColorWorker {
    fn new(mut decoder: MfDecoder) -> Result<Self> {
        let (input, rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, Planes)>(1);
        let (tx, output) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("video-color".into())
            .spawn(move || {
                init_com();
                while let Ok((bytes, mut planes)) = rx.recv() {
                    let result = decoder.decode(&bytes, |d, s| d.open(s, |p| planes.push(p)));
                    if tx.send(result.map(|_| (bytes, planes))).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| os_error("starting the color decoder", e))?;
        Ok(Self { input, output, bytes: Vec::new() })
    }
}

struct DecodeStream {
    main: MfDecoder,
    cpu_output: bool,
    aux: Option<ColorWorker>,
    held: [Planes; 2],
    conversion: Option<Duration>,
    metrics: Metrics,
    outstanding: usize,
    empty: usize,
    measured: bool,
}

impl DecodeStream {
    fn new(key: Key, texture: bool) -> Result<Self> {
        let main = MfDecoder::new(key, texture)?;
        let aux = key.format.full_chroma.then(|| ColorWorker::new(MfDecoder::new(key, texture)?)).transpose()?;
        Ok(Self {
            main,
            cpu_output: key.work == Work::DecodeCpu,
            aux,
            held: Default::default(),
            conversion: None,
            metrics: Metrics::default(),
            outstanding: 0,
            empty: 0,
            measured: false,
        })
    }

    fn feed(&mut self, data: &[u8]) -> windows::core::Result<Option<VideoFrame>> {
        let start = Instant::now();
        self.conversion = None;
        // An MFT may catch up by producing several pictures at once. Every
        // completed picture (pair for 4:4:4) releases one outstanding input.
        self.outstanding += 1;
        let output = self.decode_with(data)?;
        self.note_output(output.is_some())?;
        self.metrics.record(start.elapsed(), self.outstanding, output.is_some());
        Ok(output)
    }

    fn note_output(&mut self, produced: bool) -> windows::core::Result<()> {
        self.empty = if produced { 0 } else { self.empty + 1 };
        if self.empty > MAX_SKEW {
            return Err(MF_E_NOTACCEPTING.into());
        }
        Ok(())
    }

    fn decode_with(&mut self, data: &[u8]) -> windows::core::Result<Option<VideoFrame>> {
        let (width, height) = self.main.size;
        let Some(aux) = &mut self.aux else {
            return self.main.decode(data, |d, s| {
                self.outstanding = self.outstanding.saturating_sub(1);
                // Include GPU synchronization, staging and color conversion in
                // the comparison when the caller needs CPU pixels.
                if d.manager.is_some() && !self.cpu_output {
                    return GpuFrame::decoded(s, &d.runtime, width, height).map(VideoFrame::Gpu);
                }
                let start = Instant::now();
                let frame = d.open(s, |p| nv12_to_bgra(p.data, p.pitch, p.chroma_row, width, height))?;
                self.conversion = Some(start.elapsed());
                Ok(VideoFrame::Cpu(frame))
            });
        };
        let bad = || windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG);
        let len = data.first_chunk::<4>().map(|b| u32::from_be_bytes(*b) as usize).ok_or_else(bad)?;
        let (first, second) = data[4..].split_at_checked(len).ok_or_else(bad)?;
        let [a, b] = &mut self.held;
        aux.bytes.clear();
        aux.bytes.extend_from_slice(second);
        aux.input.send((std::mem::take(&mut aux.bytes), std::mem::take(b))).map_err(|_| invalid_pair())?;
        let result = self.main.decode(first, |d, s| d.open(s, |p| a.push(p)));
        (aux.bytes, *b) = aux.output.recv_timeout(Duration::from_secs(1)).map_err(|_| invalid_pair())??;
        result?;
        if a.overflow || b.overflow {
            return Err(invalid_pair());
        }
        // Only fully decoded pairs may be superseded. An unmatched
        // picture stays in its own queue until its counterpart arrives.
        let mut complete = false;
        while let Some((x, y)) = pair(&mut a.queue, &mut b.queue)? {
            a.spare = x;
            b.spare = y;
            self.outstanding = self.outstanding.saturating_sub(1);
            complete = true;
        }
        if !complete {
            return Ok(None);
        }
        let (x, y) = (&a.spare, &b.spare);
        let w = (width as usize).min(x.pitch).min(y.pitch) as u32 & !1;
        let h = (height as usize).min(x.row).min(y.row) as u32 & !1;
        let start = Instant::now();
        let frame = nv12_pair_to_bgra((&x.bytes, x.pitch, x.row), (&y.bytes, y.pitch, y.row), w, h);
        self.conversion = Some(start.elapsed());
        Ok(Some(VideoFrame::Cpu(frame)))
    }
}

pub(crate) struct MfVideoDecoder {
    key: Key,
    acceleration: Acceleration,
    stream: Option<DecodeStream>,
    trial: Option<DecodeStream>,
    trial_time: Duration,
    engine: Engine,
    conversion: Option<Duration>,
}

impl MfVideoDecoder {
    /// Advance both prediction chains on the same input. If only software
    /// has a first picture, publish it immediately and keep that decoder:
    /// the desktop may not change again, and the delayed GPU copy must not
    /// appear a second time. Later switches require a non-stale picture.
    fn resolve_trial(
        &mut self,
        result: windows::core::Result<Option<VideoFrame>>,
        alternative: windows::core::Result<Option<VideoFrame>>,
    ) -> windows::core::Result<Option<VideoFrame>> {
        let stream = self.stream.as_mut().unwrap();
        let trial = self.trial.as_ref().unwrap();
        let key = self.key;
        let done = stream.metrics.done() || self.trial_time >= probe::BUDGET || stream.outstanding > MAX_SKEW;
        let switch = matches!(alternative, Ok(Some(_)))
            && match &result {
                Ok(None) => stream.metrics.count == 0 || trial.outstanding < stream.outstanding,
                Err(_) => stream.metrics.count == 0 || trial.outstanding == 0,
                Ok(Some(_)) => {
                    done && trial.outstanding <= stream.outstanding
                        && trial.metrics.cost(key.fps) < stream.metrics.cost(key.fps)
                }
            };
        if switch {
            *stream = self.trial.take().unwrap();
            key.remember(Backend::Software, stream.metrics);
            return alternative;
        }
        if done || alternative.is_err() || result.is_err() {
            self.trial = None;
        }
        result
    }

    pub fn new(format: VideoFormat) -> Result<Self> {
        Self::with(format, Acceleration::Auto)
    }

    pub fn with(format: VideoFormat, acceleration: Acceleration) -> Result<Self> {
        let key = Key { format, width: 1280, height: 720, fps: DEFAULT_FPS, work: Work::DecodeVideo };
        // Check the compatibility path up front, without claiming acceleration.
        MfDecoder::new(key, false)?;
        Ok(Self {
            key,
            acceleration,
            stream: None,
            trial: None,
            trial_time: Duration::ZERO,
            engine: Engine::Unknown,
            conversion: None,
        })
    }

    fn feed(&mut self, data: &[u8], width: u32, height: u32, work: Work) -> Result<Option<VideoFrame>> {
        self.conversion = None;
        if width == 0 || height == 0 || (width | height) & 1 != 0 || width > 16384 || height > 16384 {
            return Err(PlatformError::Unsupported);
        }
        // Full chroma always merges the two NV12 pictures on the CPU.
        let work = if self.key.format.full_chroma { Work::DecodeCpu } else { work };
        let key = Key { width, height, work, ..self.key };
        let first = self.stream.is_none() || (width, height) != (self.key.width, self.key.height);
        let mut compare = false;
        if first {
            self.stream = None;
            self.trial = None;
            self.trial_time = Duration::ZERO;
            self.engine = Engine::Unknown;
            self.key = key;
            if self.acceleration == Acceleration::Auto {
                let cached = key.lookup();
                if cached.is_none_or(|c| c.backend == Backend::Texture) {
                    self.stream = DecodeStream::new(key, true).ok();
                    compare = self.stream.is_some() && cached.is_none();
                    if self.stream.is_none() {
                        key.remember(Backend::Software, Metrics::default());
                    }
                }
            }
            if self.stream.is_none() {
                self.stream = Some(DecodeStream::new(key, false)?);
            }
        } else if self.key.work != work {
            // Switching consumers is not a new keyframe. Keep the reference
            // chain but never cache a measurement mixing the two destinations.
            self.key = key;
            self.trial = None;
            let stream = self.stream.as_mut().unwrap();
            stream.cpu_output = work == Work::DecodeCpu;
            stream.measured = true;
        }
        let stream = self.stream.as_mut().unwrap();
        let start = Instant::now();
        let mut result = stream.feed(data);
        // Compare on the real bitstream, starting at its first reference.
        // A fast, non-buffering GPU doesn't need a shadow software decoder.
        if first
            && stream.main.manager.is_some()
            && (matches!(result, Ok(None))
                || (compare
                    && (work == Work::DecodeCpu
                        || start.elapsed() > Duration::from_secs_f64(1.0 / f64::from(key.fps)))))
        {
            self.trial = DecodeStream::new(key, false).ok();
        }
        let tried_software = self.trial.is_some();
        if let Some(trial) = &mut self.trial {
            let alternative = trial.feed(data);
            self.trial_time += start.elapsed();
            result = self.resolve_trial(result, alternative);
        }
        if self.stream.as_ref().unwrap().main.manager.is_some() && result.is_err() {
            // A decoder cannot resume a prediction chain on another device.
            // Remember the failure across the core's keyframe/recreate path.
            key.remember(Backend::Software, Metrics::default());
            self.stream = None;
            self.trial = None;
            self.engine = Engine::Unknown;
            if tried_software
                || (!first && (key.format.codec == VideoCodec::Av1 || !is_keyframe(data, key.format.codec)))
            {
                return Err(PlatformError::Os("video device lost; need a keyframe".into()));
            }
            self.stream = Some(DecodeStream::new(key, false)?);
            result = self.stream.as_mut().unwrap().feed(data);
        }
        let output = result.map_err(fail("decoding video"))?;
        let stream = self.stream.as_mut().unwrap();
        if output.is_some() {
            self.engine = if stream.main.manager.is_some() { Engine::Hardware } else { Engine::Software };
            self.conversion = stream.conversion;
            if self.engine == Engine::Hardware && stream.metrics.done() && !stream.measured {
                stream.measured = true;
                key.remember(Backend::Texture, stream.metrics);
            }
        }
        Ok(output)
    }
}

impl Decoder for MfVideoDecoder {
    fn set_fps(&mut self, fps: u32) {
        let fps = fps.clamp(1, 120);
        if fps != self.key.fps {
            self.key.fps = fps;
            self.stream = None;
            self.trial = None;
            self.engine = Engine::Unknown;
        }
    }

    fn engine(&self) -> Engine {
        self.engine
    }

    fn conversion_time(&self) -> Option<Duration> {
        self.conversion
    }

    fn decode_video(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<VideoFrame>> {
        self.feed(data, width, height, Work::DecodeVideo)
    }

    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<Frame>> {
        match self.feed(data, width, height, Work::DecodeCpu)? {
            Some(VideoFrame::Gpu(_)) => unreachable!("CPU decode completes readback before selection"),
            Some(VideoFrame::Cpu(frame)) => Ok(Some(frame)),
            None => Ok(None),
        }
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
    fn cadence_matches_media_type_without_rounding_drift() {
        let _runtime = Runtime::start().unwrap();
        for fps in [1, 24, 30, 59, 60, 90, 120, 144] {
            let mut clock = Clock::new(fps);
            let fps = fps.min(120);
            let ty = video_type(MFVideoFormat_NV12, 640, 360, clock.fps).unwrap();
            // SAFETY: inspect attributes on the type and samples we own.
            unsafe {
                assert_eq!(ty.GetUINT64(&MF_MT_FRAME_RATE).unwrap(), (u64::from(fps) << 32) | 1);
                let mut end = 0;
                for _ in 0..fps {
                    let s = sample_of(&[0], clock.next()).unwrap();
                    assert_eq!(s.GetSampleTime().unwrap(), end);
                    end += s.GetSampleDuration().unwrap();
                }
                assert_eq!(end, SECOND);
            }
        }
    }

    #[test]
    fn forced_software_never_advertises_hardware() {
        let options = VideoOptions::default();
        let mut enc = MfVideoEncoder::with(640, 360, &options, Acceleration::Disabled, 90).unwrap();
        let mut dec = MfVideoDecoder::with(options.format, Acceleration::Disabled).unwrap();
        dec.set_fps(90);
        assert_eq!((enc.engine(), dec.engine()), (Engine::Software, Engine::Unknown));
        for step in 0..8 {
            let data = enc.encode(&picture(640, 360, step), step == 0).unwrap();
            if !data.is_empty()
                && let Some(f) = dec.decode_video(&data, 640, 360).unwrap()
            {
                assert!(matches!(f, VideoFrame::Cpu(_)));
                assert_eq!((enc.engine(), dec.engine()), (Engine::Software, Engine::Software));
                assert!(enc.conversion_time().is_some() && dec.conversion_time().is_some());
                return;
            }
        }
        panic!("no software output");
    }

    #[test]
    fn cpu_output_is_measured_and_switching_consumers_preserves_predictions() {
        let options = VideoOptions::default();
        let (w, h, fps) = (640, 360, 79);
        let mut enc = MfVideoEncoder::with(w, h, &options, Acceleration::Disabled, fps).unwrap();
        let mut dec = MfVideoDecoder::new(options.format).unwrap();
        dec.set_fps(fps);
        let cpu = Key { width: w, height: h, fps, format: options.format, work: Work::DecodeCpu };
        let video = Key { work: Work::DecodeVideo, ..cpu };
        cpu.remember(Backend::Texture, Metrics::default());
        video.remember(Backend::Software, Metrics::default());
        for i in 0..3 {
            let data = enc.encode(&picture(w, h, i), i == 0).unwrap();
            if i == 1 {
                assert!(dec.decode_video(&data, w, h).unwrap().is_some());
                assert_eq!(dec.key, video);
            } else {
                assert!(dec.decode(&data, w, h).unwrap().is_some());
                assert_eq!(dec.key, cpu);
                let stream = dec.stream.as_ref().unwrap();
                assert!(stream.metrics.p95() >= stream.conversion.unwrap());
            }
            assert_eq!(dec.stream.as_ref().unwrap().metrics.count, i as usize + 1);
        }
        assert_eq!(video.lookup().unwrap().backend, Backend::Software);
        video.invalidate();
        cpu.invalidate();
    }

    #[test]
    fn full_chroma_uses_cpu_destination_for_both_apis() {
        let format = VideoFormat { full_chroma: true, ..Default::default() };
        let options = VideoOptions { format, ..Default::default() };
        let mut enc = MfVideoEncoder::with(640, 360, &options, Acceleration::Disabled, 71).unwrap();
        let mut dec = MfVideoDecoder::with(format, Acceleration::Disabled).unwrap();
        dec.set_fps(71);
        let first = enc.encode(&picture(640, 360, 0), true).unwrap();
        assert!(matches!(dec.decode_video(&first, 640, 360).unwrap(), Some(VideoFrame::Cpu(_))));
        assert_eq!(dec.key.work, Work::DecodeCpu);
        let next = enc.encode(&picture(640, 360, 1), false).unwrap();
        assert!(dec.decode(&next, 640, 360).unwrap().is_some());
        assert_eq!(dec.stream.as_ref().unwrap().metrics.count, 2);
    }

    #[test]
    fn restarting_discards_old_output_and_notifies_once() {
        let open = || MfVideoEncoder::with(640, 360, &VideoOptions::default(), Acceleration::Disabled, 60).unwrap();
        let mut enc = open();
        let frame = picture(640, 360, 0);
        enc.convert(&frame);
        enc.out.push_back(Timed { time: Some(0), data: vec![99] });
        assert!(!enc.take_restart());
        enc.restart(|old| {
            assert!(old.main.is_none() && old.aux.is_none());
            Ok(open())
        })
        .unwrap();
        let data = enc.encode_input(None, false).unwrap();
        assert!(enc.take_restart());
        assert!(!enc.take_restart());
        assert!(is_keyframe(&data, VideoCodec::H264));
    }

    #[test]
    fn both_sessions_are_gone_even_if_reopening_fails() {
        let options =
            VideoOptions { format: VideoFormat { full_chroma: true, ..Default::default() }, ..Default::default() };
        let mut enc = MfVideoEncoder::with(640, 360, &options, Acceleration::Disabled, 60).unwrap();
        assert!(enc.aux.is_some());
        let result = enc.restart(|old| {
            assert!(old.main.is_none() && old.aux.is_none());
            Err(PlatformError::Unsupported)
        });
        assert!(result.is_err());
        assert!(!enc.take_restart());
        assert!(enc.pending().is_err());
    }

    #[test]
    fn a_still_first_frame_does_not_wait_for_more_input_or_replay() {
        let options = VideoOptions::default();
        let mut enc = MfVideoEncoder::with(640, 360, &options, Acceleration::Disabled, 81).unwrap();
        let mut dec = MfVideoDecoder::new(options.format).unwrap();
        let key = Key { width: 640, height: 360, format: options.format, fps: 81, work: Work::DecodeVideo };
        dec.key = key;
        dec.stream = Some(DecodeStream::new(key, false).unwrap());
        dec.trial = Some(DecodeStream::new(key, false).unwrap());
        let first = enc.encode(&Frame::filled(640, 360, [0, 0, 0, 255]), true).unwrap();
        let alternative = dec.trial.as_mut().unwrap().feed(&first);
        let shown = dec.resolve_trial(Ok(None), alternative).unwrap();
        assert!(matches!(shown, Some(VideoFrame::Cpu(f)) if f.bgra[0] < 10));
        assert!(dec.trial.is_none());
        // The retained chain consumes the next (predicted) picture exactly once.
        let second = enc.encode(&Frame::filled(640, 360, [255; 4]), false).unwrap();
        let shown = dec.decode_video(&second, 640, 360).unwrap();
        assert!(matches!(shown, Some(VideoFrame::Cpu(f)) if f.bgra[0] > 240));
        key.invalidate();
    }

    #[test]
    fn software_must_produce_before_winning_and_cannot_stall_forever() {
        let mut dec = MfVideoDecoder::new(VideoFormat::default()).unwrap();
        dec.key.fps = 83;
        dec.stream = Some(DecodeStream::new(dec.key, false).unwrap());
        dec.trial = Some(DecodeStream::new(dec.key, false).unwrap());
        assert!(dec.resolve_trial(Err(invalid_pair()), Ok(None)).is_err());
        assert!(dec.key.lookup().is_none());
        let stream = dec.stream.as_mut().unwrap();
        for _ in 0..MAX_SKEW {
            stream.note_output(false).unwrap();
        }
        stream.note_output(true).unwrap();
        for _ in 0..MAX_SKEW {
            stream.note_output(false).unwrap();
        }
        assert!(stream.note_output(false).is_err());
    }

    #[test]
    fn forced_software_errors_leave_auto_preference_alone() {
        let options = VideoOptions::default();
        let mut enc = MfVideoEncoder::with(640, 360, &options, Acceleration::Disabled, 73).unwrap();
        for backend in [Backend::Texture, Backend::HardwareMemory, Backend::Software] {
            enc.key.remember(backend, Metrics::default());
            // Two overdue pictures: a late output from opening can answer
            // one of them.
            enc.waiting.extend([Instant::now() - probe::BUDGET * 2; 2]);
            assert!(enc.pending().is_err());
            assert_eq!(enc.key.lookup().unwrap().backend, backend);
            enc.waiting.clear();
        }
        enc.key.remember(Backend::Texture, Metrics::default());
        enc.main = None;
        assert!(enc.encode(&Frame::new(640, 360), true).is_err());
        assert_eq!(enc.key.lookup().unwrap().backend, Backend::Texture);
        enc.key.invalidate();
    }

    #[test]
    fn auto_errors_invalidate_only_the_decision_used_to_open() {
        let options = VideoOptions::default();
        let key =
            Key { width: 640, height: 360, format: options.format, fps: 74, work: Work::Encode { quality: false } };
        let open = || MfVideoEncoder::with(640, 360, &options, Acceleration::Auto, key.fps).unwrap();
        key.remember(Backend::Software, Metrics::default());
        let mut enc = open();
        enc.waiting.push_back(Instant::now() - probe::BUDGET);
        assert!(enc.pending().is_err());
        assert!(key.lookup().is_none());

        key.remember(Backend::Software, Metrics::default());
        let mut enc = open();
        enc.main = None;
        assert!(enc.encode(&Frame::new(640, 360), true).is_err());
        assert!(key.lookup().is_none());

        for newer in [Backend::HardwareMemory, Backend::Software] {
            key.remember(Backend::Software, Metrics::default());
            let mut stale = open();
            // Another stream publishes its decision before the old one fails.
            key.remember(newer, Metrics::default());
            stale.waiting.push_back(Instant::now() - probe::BUDGET);
            assert!(stale.pending().is_err());
            assert_eq!(key.lookup().unwrap().backend, newer);
        }
        key.invalidate();
    }

    #[test]
    fn fallback_can_invalidate_its_own_new_preference() {
        let options = VideoOptions::default();
        let mut enc = MfVideoEncoder::with(640, 360, &options, Acceleration::Disabled, 75).unwrap();
        // Model a failed Auto hardware session without requiring a GPU,
        // the second within a minute.
        enc.main = None;
        enc.backend = Backend::HardwareMemory;
        enc.reopened = Some(Instant::now());
        enc.preference = enc.key.remember_encoder(enc.backend, Metrics::default());
        enc.encode(&Frame::new(640, 360), true).unwrap();
        assert!(enc.take_restart());
        assert_eq!(enc.key.lookup().unwrap().backend, Backend::Software);
        enc.main = None;
        assert!(enc.pending().is_err());
        assert!(enc.key.lookup().is_none());
    }

    #[test]
    fn a_stalled_hardware_session_is_replaced_by_hardware_once_a_minute() {
        let options = VideoOptions::default();
        let Ok(mut enc) = MfVideoEncoder::with(640, 360, &options, Acceleration::Auto, 76) else { return };
        if enc.backend == Backend::Software {
            enc.key.invalidate();
            return;
        }
        enc.backend = Backend::HardwareMemory;
        enc.main = None;
        enc.encode(&Frame::new(640, 360), true).unwrap();
        assert!(enc.take_restart());
        assert_eq!(enc.backend, Backend::HardwareMemory);
        assert!(enc.reopened.is_some());
        assert_eq!(enc.key.lookup().unwrap().backend, Backend::HardwareMemory);
        enc.main = None;
        enc.encode(&Frame::new(640, 360), true).unwrap();
        assert!(enc.take_restart());
        assert_eq!(enc.backend, Backend::Software);
        enc.key.invalidate();
    }

    #[test]
    fn non_dxgi_decoder_output_recovers_on_the_same_keyframe() {
        let options = VideoOptions::default();
        let mut enc = MfVideoEncoder::with(640, 360, &options, Acceleration::Disabled, 77).unwrap();
        let data = enc.encode(&picture(640, 360, 0), true).unwrap();
        assert!(is_keyframe(&data, options.format.codec));
        let key = Key { width: 640, height: 360, format: options.format, fps: 77, work: Work::DecodeVideo };
        let mut stream = DecodeStream::new(key, false).unwrap();
        // Model a driver which accepts the manager yet returns system memory.
        // Do not remove or reset the shared device to exercise recovery.
        let Ok(accelerated) = MfDecoder::new(key, true) else { return };
        stream.main.manager = accelerated.manager;
        let mut dec = MfVideoDecoder::new(options.format).unwrap();
        dec.key = key;
        dec.stream = Some(stream);
        let output = dec.decode_video(&data, 640, 360).unwrap();
        assert!(matches!(output, Some(VideoFrame::Cpu(_))));
        assert_eq!(dec.engine(), Engine::Software);
        assert_eq!(key.lookup().unwrap().backend, Backend::Software);
        key.invalidate();
    }

    fn nv12_source(src: &Frame) -> VideoFrame {
        use windows::Win32::Graphics::Direct3D11::{D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC};
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
        let device = video_device().unwrap();
        let (w, h) = (src.width, src.height);
        let mut bytes = vec![];
        bgra_to_nv12(src, w, h, &mut bytes);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: w,
            SysMemSlicePitch: bytes.len() as u32,
        };
        let mut texture = None;
        // SAFETY: one subresource containing both NV12 planes.
        unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut texture)).unwrap() };
        VideoFrame::Gpu(GpuFrame::new(texture.unwrap(), 0, w, h))
    }

    /// Compare forced texture submissions, the real Auto selector and an
    /// injected resource shortage on one continuous H.264 prediction chain.
    #[test]
    #[ignore]
    fn h264_midstream() {
        let (w, h) = super::super::codec_bench::watcher();
        let src = picture(w, h, 1);
        let frame = nv12_source(&src);
        let VideoFrame::Gpu(f) = &frame else { unreachable!() };
        let options = VideoOptions::default();
        let key = Key { width: w, height: h, format: options.format, fps: 120, work: Work::Encode { quality: false } };
        for mode in ["exhaust", "forced", "auto"] {
            key.invalidate();
            let mut enc = if mode == "auto" {
                MfVideoEncoder::with(w, h, &options, Acceleration::Auto, 120).unwrap()
            } else {
                MfVideoEncoder::open(key, &options, Backend::Texture).unwrap()
            };
            let mut dec = MfVideoDecoder::new(options.format).unwrap();
            dec.set_fps(120);
            let mut pictures = 0;
            let mut restarts = 0;
            let mut need_key = true;
            let mut injected = false;
            let mut recovered = 0;
            let start = Instant::now();
            println!("{mode} opened {:?}", enc.backend);
            for index in 0..96 {
                if index == 61 && mode == "exhaust" && enc.accepts_texture() {
                    // Finish earlier GPU work before occupying all free slots.
                    // Otherwise a late release may undo the injected shortage.
                    let until = Instant::now() + Duration::from_millis(150);
                    while !enc.waiting.is_empty() && Instant::now() < until {
                        enc.main.as_mut().unwrap().collect(&mut enc.out, 0, until).unwrap();
                        let packet = enc.collect_ready().unwrap();
                        if !packet.is_empty() && dec.decode_video(&packet, w, h).unwrap().is_some() {
                            pictures += 1;
                        }
                    }
                }
                let pool = enc.main.as_ref().and_then(|m| m.pool.as_ref());
                let free = pool.and_then(|p| p.free().ok());
                let mut held = Vec::new();
                if index == 61
                    && mode == "exhaust"
                    && let Some(pool) = pool
                {
                    let mut clock = Clock::new(120);
                    for _ in 0..pool.free().unwrap() {
                        held.push(pool.input(&[], Some(f), clock.next()).unwrap());
                    }
                    println!(
                        "injecting at {index}: free before={free:?}, holding {}, after={:?}",
                        held.len(),
                        pool.free()
                    );
                    injected = true;
                }
                let before = Instant::now();
                let output = if mode == "forced" {
                    match enc.submit(Some(f), index == 0) {
                        Ok(data) => data,
                        Err(e) => {
                            println!(
                                "forced failure index={index} elapsed={:?} free={free:?} outstanding={} oldest={:?}: {e}",
                                before.elapsed(),
                                enc.waiting.len(),
                                enc.waiting.front().map(Instant::elapsed)
                            );
                            break;
                        }
                    }
                } else if enc.accepts_texture() {
                    enc.encode_video(&frame, index == 0).unwrap()
                } else {
                    enc.encode(&src, index == 0).unwrap()
                };
                drop(held);
                let restarted = enc.take_restart();
                if injected && index == 61 {
                    assert!(restarted);
                }
                if restarted {
                    println!("restart at {index} → {:?}, free before={free:?}", enc.backend);
                    restarts += 1;
                    need_key = true;
                    recovered = 0;
                }
                if index == 60 || index == 61 || index == 95 {
                    println!(
                        "{mode} index={index} free={free:?} held={} cost={:?}",
                        enc.waiting.len(),
                        before.elapsed()
                    );
                }
                if !output.is_empty() {
                    if need_key {
                        assert!(is_keyframe(&output, VideoCodec::H264));
                        need_key = false;
                    }
                    if dec.decode_video(&output, w, h).unwrap().is_some() {
                        pictures += 1;
                        if restarts > 0 {
                            recovered += 1;
                        }
                    }
                }
            }
            println!(
                "{mode}: {pictures}/96 in {:?}, restarts={restarts}, recovered={recovered}, final={:?}",
                start.elapsed(),
                enc.backend
            );
            assert!(restarts <= 2);
            if injected {
                assert!(restarts > 0);
            }
            if mode != "forced" {
                assert!(pictures > 0 && (restarts == 0 || recovered > 0));
            }
        }
    }

    /// Replay the same H.264 packets without the encoder, transport or viewer.
    /// A DXGI sample is ready for GPU consumers before it is readable by the CPU.
    #[test]
    #[ignore = "local DXVA and CPU conversion timing; run in release"]
    fn decode_stages() {
        use std::hint::black_box;
        let (w, h) = (1920, 1080);
        let options = VideoOptions::default();
        let key = Key { width: w, height: h, format: options.format, fps: 60, work: Work::DecodeVideo };
        let mut enc = MfVideoEncoder::with(w, h, &options, Acceleration::Disabled, key.fps).unwrap();
        let mut packets = vec![];
        let report = |label: &str, mut times: Vec<Duration>| {
            times.sort_unstable();
            let n = times.len();
            println!("{label} n={n} p50={:?} p95={:?}", times[n / 2], times[n * 95 / 100]);
        };
        let mut prepare = vec![];
        for i in 0..24 {
            let frame = picture(w, h, i);
            let data = enc.encode(&frame, i == 0).unwrap();
            prepare.push(enc.conversion_time().unwrap());
            if !data.is_empty() {
                packets.push(data);
            }
        }
        drop(enc);
        report("BGRA -> NV12", prepare);
        assert!(packets.len() >= 20);
        {
            use windows::Win32::Graphics::Direct3D11::D3D11_BOX;
            let mut dec = DecodeStream::new(key, true).unwrap();
            let VideoFrame::Gpu(dst) = nv12_source(&Frame::new(w, h)) else { unreachable!() };
            let area = D3D11_BOX { right: w, bottom: h, back: 1, ..Default::default() };
            // SAFETY: copy only the visible NV12 rectangle to the shared device.
            // One final staging Map on that destination waits for all copies.
            let context = unsafe { video_device().unwrap().GetImmediateContext().unwrap() };
            let mut count = 0;
            let start = Instant::now();
            for packet in packets.iter().cycle().take(192) {
                if let Some(VideoFrame::Gpu(f)) = dec.feed(packet).unwrap() {
                    unsafe {
                        context.CopySubresourceRegion(&dst.texture, 0, 0, 0, 0, &f.texture, f.subresource, Some(&area));
                    }
                    count += 1;
                }
            }
            let sync = Instant::now();
            let y = dst.read(|p| p.data[128]).unwrap();
            let elapsed = start.elapsed();
            assert!(count > 0 && y > 16);
            println!(
                "DXVA + GPU copy n={count} elapsed={elapsed:?} final Map={:?} fps={:.1}",
                sync.elapsed(),
                f64::from(count) / elapsed.as_secs_f64()
            );
        }
        for mode in ["GPU", "readback", "CPU", "software"] {
            let mut dec = DecodeStream::new(key, mode != "software").unwrap();
            let mut total = vec![];
            let mut submit = vec![];
            let mut mapping = vec![];
            let mut conversion = vec![];
            for (i, packet) in packets.iter().enumerate() {
                let start = Instant::now();
                let Some(frame) = dec.feed(packet).unwrap() else { continue };
                let decoded = start.elapsed();
                if i < 3 {
                    continue;
                }
                submit.push(decoded);
                if let VideoFrame::Gpu(f) = &frame {
                    if mode != "GPU" {
                        let begin = Instant::now();
                        f.read(|p| {
                            mapping.push(begin.elapsed());
                            if mode == "CPU" {
                                let color = Instant::now();
                                let bgra = nv12_to_bgra(p.data, p.pitch, p.chroma_row, w, h);
                                conversion.push(color.elapsed());
                                black_box(bgra);
                            } else {
                                black_box(p.data[0]);
                            }
                        })
                        .unwrap();
                    }
                } else {
                    conversion.push(dec.conversion.unwrap());
                }
                total.push(start.elapsed());
            }
            report(mode, total);
            report("  feed", submit);
            if !mapping.is_empty() {
                report("  copy + map", mapping);
            }
            if !conversion.is_empty() {
                report("  NV12 -> BGRA", conversion);
            }
        }
        for work in [Work::DecodeCpu, Work::DecodeVideo, Work::DecodeCpu] {
            let mut dec = MfVideoDecoder::new(key.format).unwrap();
            let mut times = vec![];
            for (i, packet) in packets.iter().enumerate() {
                let start = Instant::now();
                if work == Work::DecodeCpu {
                    black_box(dec.decode(packet, w, h).unwrap().unwrap());
                } else {
                    black_box(dec.decode_video(packet, w, h).unwrap().unwrap());
                }
                if i >= 8 {
                    times.push(start.elapsed());
                }
            }
            report(&format!("Auto {work:?} {:?}", dec.engine()), times);
        }
    }

    #[test]
    #[ignore = "local H.264 transforms; run in release"]
    fn encoder_stages() {
        let (w, h) = (1920, 1080);
        let options = VideoOptions::default();
        let key = Key { width: w, height: h, format: options.format, fps: 60, work: Work::Encode { quality: false } };
        let frame = picture(w, h, 1);
        for backend in [Some(Backend::Texture), Some(Backend::HardwareMemory), Some(Backend::Software), None] {
            for strict in [true, false] {
                if strict && matches!(backend, Some(Backend::Software) | None) {
                    continue;
                }
                let mut enc = if let Some(b) = backend {
                    let Ok(enc) = MfVideoEncoder::open(key, &options, b) else { continue };
                    enc
                } else {
                    key.invalidate();
                    MfVideoEncoder::with(w, h, &options, Acceleration::Auto, 60).unwrap()
                };
                let mut stages = [vec![], vec![], vec![], vec![]];
                let mut produced = 0;
                let start = Instant::now();
                for i in 0..30 {
                    let t = Instant::now();
                    enc.convert(&frame);
                    let converted = Instant::now();
                    let mut data = match if backend.is_some() {
                        enc.submit(None, i == 0)
                    } else {
                        Ok(enc.encode_input(None, i == 0).unwrap())
                    } {
                        Ok(data) => data,
                        Err(e) => {
                            println!("submit {i}: {e}");
                            break;
                        }
                    };
                    let submitted = Instant::now();
                    if strict {
                        while data.is_empty() {
                            std::thread::yield_now();
                            match enc.pending() {
                                Ok(d) => data = d,
                                Err(e) => {
                                    println!(
                                        "pending {i}: {e}, wanted={} held={}",
                                        enc.main.as_ref().unwrap().wanted,
                                        enc.waiting.len()
                                    );
                                    break;
                                }
                            }
                        }
                        if data.is_empty() {
                            break;
                        }
                    }
                    let done = Instant::now();
                    produced += usize::from(!data.is_empty());
                    stages[0].push(converted - t);
                    stages[1].push(submitted - converted);
                    stages[2].push(done - submitted);
                    stages[3].push(done - t);
                }
                let p50 = stages.map(|mut times| {
                    times.sort_unstable();
                    times.get(times.len() / 2).copied()
                });
                println!(
                    "{backend:?} strict={strict} n={produced} final={:?} held={} elapsed={:?} p50 conversion/submit/pending/total={p50:?}",
                    enc.backend,
                    enc.waiting.len(),
                    start.elapsed()
                );
            }
        }
    }

    /// Uses a synthetic, immutable NV12 source. No desktop or network access.
    #[test]
    #[ignore]
    fn texture_round_trip() {
        let (w, h) = super::super::codec_bench::watcher();
        let src = picture(w, h, 1);
        let frame = nv12_source(&src);
        let mut verified = 0;
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            let options = VideoOptions { format: VideoFormat { codec, full_chroma: false }, ..Default::default() };
            for fps in [60, 120] {
                let key =
                    Key { width: w, height: h, format: options.format, fps, work: Work::Encode { quality: false } };
                let mut enc = match MfVideoEncoder::open(key, &options, Backend::Texture) {
                    Ok(e) => e,
                    Err(e) => {
                        println!("{codec:?} {fps}: texture unavailable: {e}");
                        continue;
                    }
                };
                let mut dec = MfVideoDecoder::new(options.format).unwrap();
                dec.set_fps(fps);
                let mut last = None;
                let mut timings = Vec::new();
                let mut latency = Vec::new();
                let mut submitted = VecDeque::new();
                let mut decode = Vec::new();
                let mut held = 0;
                let mut surfaces = 0;
                let mut pictures = 0;
                let total = Instant::now();
                for step in 0..120 {
                    let start = Instant::now();
                    submitted.push_back(start);
                    let VideoFrame::Gpu(f) = &frame else { unreachable!() };
                    let data = match enc.submit(Some(f), step == 0) {
                        Ok(data) => data,
                        Err(e) => {
                            println!("{codec:?} {fps}: input failed: {e}");
                            break;
                        }
                    };
                    held += usize::from(data.is_empty());
                    timings.push(start.elapsed());
                    if !data.is_empty() {
                        latency.push(submitted.pop_front().unwrap().elapsed());
                        let start = Instant::now();
                        if let Some(f) = dec.decode_video(&data, w, h).unwrap() {
                            pictures += 1;
                            surfaces += usize::from(matches!(f, VideoFrame::Gpu(_)));
                            last = Some(f);
                        }
                        decode.push(start.elapsed());
                    }
                }
                let elapsed = total.elapsed();
                let Some(decoded) = last else {
                    println!("{codec:?} {fps}: no decoded output, {} submissions, {held} held", timings.len());
                    drop(enc);
                    let fallback = MfVideoEncoder::with(w, h, &options, Acceleration::Auto, fps);
                    println!("automatic retry: {:?}", fallback.as_ref().map(|e| e.backend));
                    if let Ok(mut fallback) = fallback {
                        let mut produced = 0;
                        for i in 0..16 {
                            match fallback.encode_video(&frame, i == 0) {
                                Ok(data) if !data.is_empty() => {
                                    if dec.decode_video(&data, w, h).unwrap().is_some() {
                                        produced += 1;
                                    }
                                }
                                Ok(_) => (),
                                Err(e) => {
                                    println!("fallback failed: {e}");
                                    break;
                                }
                            }
                        }
                        println!("automatic {:?}: {produced} pictures decoded", fallback.backend);
                    }
                    continue;
                };
                let m = dec.stream.as_ref().unwrap().metrics;
                let p95 = |v: &mut [Duration]| {
                    v.sort_unstable();
                    v[(v.len() * 95).div_ceil(100) - 1]
                };
                println!(
                    "{codec:?} {w}x{h}@{fps}: encode {:?}/texture p95={:?} input-to-output p95={:?} held={held}, decode {:?} p95={:?} held={} DXGI={surfaces}/{} sequential={:.1} fps",
                    enc.engine(),
                    p95(&mut timings),
                    p95(&mut latency),
                    dec.engine(),
                    p95(&mut decode),
                    m.held,
                    timings.len(),
                    f64::from(pictures) / elapsed.as_secs_f64()
                );
                let got = match decoded {
                    VideoFrame::Cpu(f) => f,
                    VideoFrame::Gpu(f) => f.to_cpu().unwrap(),
                };
                let error: u64 = src.bgra.iter().zip(&got.bgra).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
                assert!(error / (got.bgra.len() as u64) < 12, "texture corrupted");
                verified += surfaces;
            }
        }
        assert!(verified > 0, "no DXGI output verified");
    }

    /// Exercise the exact startup policy, including the clean instance that
    /// replaces a synthetic probe. Never assume an optional codec exists.
    #[test]
    #[ignore]
    fn automatic_backends() {
        let (w, h) = super::super::codec_bench::watcher();
        let src = picture(w, h, 0);
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            let options = VideoOptions { format: VideoFormat { codec, full_chroma: false }, ..Default::default() };
            for fps in [60, 120] {
                let start = Instant::now();
                let result = MfVideoEncoder::with(w, h, &options, Acceleration::Auto, fps);
                let elapsed = start.elapsed();
                let mut enc = match result {
                    Ok(e) => e,
                    Err(e) if codec != VideoCodec::H264 => {
                        println!("{codec:?}@{fps} unavailable after {elapsed:?}: {e}");
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                let choice = enc.key.lookup().unwrap();
                let mut dec = MfVideoDecoder::new(options.format).unwrap();
                dec.set_fps(fps);
                let mut packets = 0;
                let mut pictures = 0;
                for i in 0..16 {
                    let packet = match enc.encode(&src, i == 0) {
                        Ok(packet) => packet,
                        Err(e) if codec != VideoCodec::H264 => {
                            println!("{codec:?}@{fps} runtime failure: {e}");
                            break;
                        }
                        Err(e) => panic!("{e}"),
                    };
                    if !packet.is_empty() {
                        packets += 1;
                        pictures += usize::from(dec.decode_video(&packet, w, h).unwrap().is_some());
                    }
                }
                println!(
                    "{codec:?}@{fps} open={elapsed:?} probe={:?} p95={:?} held={} real={:?} packets={packets}/16 decoded={pictures} {:?}",
                    choice.backend,
                    (choice.metrics.count > 0).then(|| choice.metrics.p95()),
                    choice.metrics.held,
                    enc.backend,
                    dec.engine()
                );
                if codec == VideoCodec::H264 {
                    assert!(pictures > 0);
                }
            }
        }
    }

    fn round_trip(options: VideoOptions) -> f64 {
        let (w, h) = (640, 360);
        let mut enc = MfVideoEncoder::new(w, h, &options).unwrap();
        let mut dec = MfVideoDecoder::new(options.format).unwrap();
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
            let first = if options.format.full_chroma { &data[4..] } else { &data[..] };
            started |= is_keyframe(first, options.format.codec);
            assert!(started, "the first data is a keyframe");
            if let Some(f) = dec.decode(&data, w, h).unwrap() {
                shown = Some((step, f));
            }
        }
        let (step, got) = shown.expect("the decoder showed something");
        assert_eq!((got.width, got.height), (w, h));
        let want = picture(w, h, step);
        let diff: u64 = want.bgra.iter().zip(&got.bgra).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        diff as f64 / want.bgra.len() as f64
    }

    #[test]
    fn delayed_color_never_borrows_a_newer_picture() {
        let stamp = |id| Timed { time: Some(id), data: id };
        let mut main = VecDeque::from([stamp(1), stamp(2)]);
        let mut color = VecDeque::new();
        assert_eq!(pair(&mut main, &mut color).unwrap(), None);
        color.push_back(stamp(1));
        assert_eq!(pair(&mut main, &mut color).unwrap(), Some((1, 1)));
        color.push_back(stamp(2));
        color.push_back(stamp(3));
        assert_eq!(pair(&mut main, &mut color).unwrap(), Some((2, 2)));
        assert_eq!(pair(&mut main, &mut color).unwrap(), None);
        main.push_back(stamp(4));
        assert!(pair(&mut main, &mut color).is_err());
    }

    #[test]
    fn video_comes_back_close_to_what_went_in() {
        let mean = round_trip(VideoOptions::default());
        assert!(mean < 12.0, "the picture differs by {mean:.1} per channel on average");
    }

    #[test]
    fn full_color_video_comes_back_closer() {
        let options = VideoOptions {
            format: VideoFormat { codec: VideoCodec::H264, full_chroma: true },
            rate: Rate::Quality { qp: 18 },
            still_qp: 10,
        };
        let mean = round_trip(options);
        assert!(mean < 4.0, "the picture differs by {mean:.1} per channel on average");
    }

    #[test]
    fn keyframes_are_found_in_each_codec() {
        assert!(is_keyframe(&[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 2], VideoCodec::H264));
        assert!(!is_keyframe(&[0, 0, 0, 1, 0x41, 2], VideoCodec::H264));
        // HEVC: an IDR slice (type 19) after a VPS (32).
        assert!(is_keyframe(&[0, 0, 1, 0x40, 1, 0, 0, 1, 0x26, 1], VideoCodec::Hevc));
        assert!(has_parameters(&[0, 0, 1, 0x40, 1], VideoCodec::Hevc));
        assert!(!is_keyframe(&[0, 0, 1, 0x02, 1], VideoCodec::Hevc));
    }

    /// Lists the video encoders and decoders this computer has. Run with
    /// `cargo test -p otherdesk-platform -- --ignored --nocapture codecs_here`.
    #[test]
    #[ignore]
    fn codecs_here() {
        use windows::Win32::Media::MediaFoundation::MFT_FRIENDLY_NAME_Attribute;
        let _runtime = Runtime::start().unwrap();
        let name = |a: &IMFActivate| {
            let mut buf = [0u16; 256];
            let mut len = 0;
            // SAFETY: reads a string attribute into a buffer of its size.
            match unsafe { a.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)) } {
                Ok(()) => String::from_utf16_lossy(&buf[..len as usize]),
                Err(_) => "?".into(),
            }
        };
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            for (kind, flags) in [("hardware", MFT_ENUM_FLAG_HARDWARE), ("software", MFT_ENUM_FLAG_SYNCMFT)] {
                for a in find(MFT_CATEGORY_VIDEO_ENCODER, flags, MFVideoFormat_NV12, subtype(codec)) {
                    println!("{codec:?} encoder ({kind}): {}", name(&a));
                }
            }
            for a in find(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT, subtype(codec), MFVideoFormat_NV12) {
                println!("{codec:?} decoder: {}", name(&a));
            }
        }
    }
}
