//! Video through Media Foundation, the codecs that come with Windows: the
//! graphics chip's encoders when there are (H.264, and HEVC and AV1 on
//! newer chips; they run asynchronously), Microsoft's software one for
//! H.264 otherwise, and the decoders Windows has (H.264 always, HEVC and
//! AV1 with their extensions from the Store).

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncSliceControlMode, CODECAPI_AVEncSliceControlSize,
    CODECAPI_AVEncVideoEncodeQP, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVEncVideoMaxQP, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_DECODER,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_Quality,
    eAVEncH264VProfile_Base, eAVEncH264VProfile_High, eAVEncH264VProfile_Main, eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::clipboard::os_error;
use crate::screen::{
    Decoder, Encoder, Frame, Rate, VideoCodec, VideoFormat, VideoOptions, bgra_to_nv12, bgra_to_nv12_pair,
    nv12_pair_to_bgra, nv12_to_bgra, video_size,
};
use crate::{PlatformError, Result};

const FPS: u32 = 60;
/// 100-nanosecond units, Media Foundation's clock.
const SECOND: i64 = 10_000_000;
/// The coarsest quantizer H.264 and HEVC have (encoders map it for AV1).
const COARSEST: u8 = 51;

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

/// One video encoder, fed NV12.
struct MfEncoder {
    mft: IMFTransform,
    codec: VideoCodec,
    api: Option<ICodecAPI>,
    /// Set for the graphics chip's encoders, which say when they want
    /// input and have output through events.
    events: Option<IMFMediaEventGenerator>,
    /// Inputs the asynchronous encoder asked for and hasn't had yet.
    wanted: u32,
    started: Instant,
    /// The parameter sets, for decoders joining at a keyframe.
    header: Vec<u8>,
    _runtime: Runtime,
}

// SAFETY: Media Foundation transforms may be used from any thread, one at a
// time, which `&mut self` ensures.
unsafe impl Send for MfEncoder {}

impl MfEncoder {
    fn new(width: u32, height: u32, codec: VideoCodec, rate: Rate) -> Result<Self> {
        let runtime = Runtime::start()?;
        let mut last_error = None;
        // Software encoders only for H.264: Windows has none for AV1, and
        // its HEVC one is too slow for a screen.
        let kinds: &[MFT_ENUM_FLAG] = match codec {
            VideoCodec::H264 => &[MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SYNCMFT],
            _ => &[MFT_ENUM_FLAG_HARDWARE],
        };
        for &flags in kinds {
            for activate in find(MFT_CATEGORY_VIDEO_ENCODER, flags, MFVideoFormat_NV12, subtype(codec)) {
                // SAFETY: activating a registered transform.
                let Ok(mft) = (unsafe { activate.ActivateObject::<IMFTransform>() }) else { continue };
                match Self::configure(&mft, width, height, codec, rate) {
                    Ok((api, events)) => {
                        let header = sequence_header(&mft);
                        return Ok(MfEncoder {
                            mft,
                            codec,
                            api,
                            events,
                            wanted: 0,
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
            None => PlatformError::Os(format!("this computer has no {codec:?} video encoder")),
        })
    }

    #[allow(clippy::type_complexity)]
    fn configure(
        mft: &IMFTransform,
        width: u32,
        height: u32,
        codec: VideoCodec,
        rate: Rate,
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
            // What the output type says it averages; with a fixed quantizer
            // only a hint, sized for a busy screen.
            let bitrate = match rate {
                Rate::Bitrate(b) => b,
                Rate::Quality { .. } => (u64::from(width) * u64::from(height) * u64::from(FPS)).min(500_000_000) as u32,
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
                // A keyframe every 10 seconds, and whenever asked.
                let _ = c.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(FPS * 10));
                // Slices of a few rows of blocks each, so the decoder can
                // work on a picture with all its threads at once. (Not for
                // HEVC, whose encoders then refuse the output type.)
                if codec == VideoCodec::H264 {
                    let rows = height.div_ceil(16);
                    let _ = c.SetValue(&CODECAPI_AVEncSliceControlMode, &VARIANT::from(2u32));
                    let _ = c.SetValue(&CODECAPI_AVEncSliceControlSize, &VARIANT::from(rows.div_ceil(8).max(1)));
                }
            }
            let output = video_type(subtype(codec), width, height)?;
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
            let mut set = false;
            for &p in profiles {
                output.SetUINT32(&MF_MT_MPEG2_PROFILE, p)?;
                if mft.SetOutputType(0, &output, 0).is_ok() {
                    set = true;
                    break;
                }
            }
            if !set {
                let _ = output.DeleteItem(&MF_MT_MPEG2_PROFILE);
                mft.SetOutputType(0, &output, 0)?;
            }
            mft.SetInputType(0, &video_type(MFVideoFormat_NV12, width, height)?, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok((api, events))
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

    /// Handles the asynchronous encoder's events until there are none, or,
    /// with `block`, until it wants input.
    fn pump(&mut self, out: &mut Samples, block: bool) -> windows::core::Result<()> {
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
                bytes_of(&sample, out)?;
            }
        }
    }

    /// Hands the encoder a picture; a synchronous one encodes it into `out`
    /// right away.
    fn submit(&mut self, nv12: &[u8], keyframe: bool, time: i64, out: &mut Samples) -> windows::core::Result<()> {
        let sample = sample_of(nv12, time)?;
        if keyframe && let Some(c) = &self.api {
            // SAFETY: a documented encoder setting.
            let _ = unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }
        if self.events.is_some() {
            self.pump(out, false)?;
            while self.wanted == 0 {
                self.pump(out, true)?;
            }
            self.wanted -= 1;
            // SAFETY: the encoder asked for this input.
            unsafe { self.mft.ProcessInput(0, &sample, 0)? };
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
            self.pump(out, false)?;
            if out.len() > had || Instant::now() >= until {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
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
    main: MfEncoder,
    aux: Option<MfEncoder>,
    options: VideoOptions,
    width: u32,
    height: u32,
    nv12: Vec<u8>,
    nv12_aux: Vec<u8>,
    /// What each made and isn't sent yet: a pair goes out together.
    out: Samples,
    out_aux: Samples,
    resync: bool,
}

impl MfVideoEncoder {
    pub fn new(width: u32, height: u32, options: &VideoOptions) -> Result<Self> {
        let (width, height) = video_size(width, height, None);
        if width < 16 || height < 16 {
            return Err(PlatformError::Os(format!("a {width}x{height} screen is too small to share")));
        }
        let codec = options.format.codec;
        let main = MfEncoder::new(width, height, codec, options.rate)?;
        let aux =
            if options.format.full_chroma { Some(MfEncoder::new(width, height, codec, options.rate)?) } else { None };
        Ok(MfVideoEncoder {
            main,
            aux,
            options: *options,
            width,
            height,
            nv12: Vec::new(),
            nv12_aux: Vec::new(),
            out: Samples::new(),
            out_aux: Samples::new(),
            resync: false,
        })
    }

    /// What is ready to send: the picture, or both halves of it.
    fn ready(&mut self) -> Vec<u8> {
        let Some(aux) = &mut self.aux else {
            return self.out.pop_front().map(|p| self.main.with_header(p.data)).unwrap_or_default();
        };
        let (main, second) = match pair(&mut self.out, &mut self.out_aux) {
            Ok(Some(pair)) => pair,
            Ok(None) => return Vec::new(),
            Err(_) => {
                // Broken prediction chains must resume from a keyframe.
                self.out.clear();
                self.out_aux.clear();
                self.resync = true;
                return Vec::new();
            }
        };
        let main = self.main.with_header(main);
        let second = aux.with_header(second);
        let mut data = Vec::with_capacity(4 + main.len() + second.len());
        data.extend_from_slice(&(main.len() as u32).to_be_bytes());
        data.extend(main);
        data.extend(second);
        data
    }

    fn feed(&mut self, frame: &Frame, keyframe: bool) -> windows::core::Result<Vec<u8>> {
        match &self.aux {
            None => bgra_to_nv12(frame, self.width, self.height, &mut self.nv12),
            Some(_) => bgra_to_nv12_pair(frame, self.width, self.height, &mut self.nv12, &mut self.nv12_aux),
        }
        // Both are given their picture before waiting for either, so a
        // graphics chip encodes them at once.
        let had = (self.out.len(), self.out_aux.len());
        let time = i64::try_from(self.main.started.elapsed().as_nanos() / 100).unwrap_or(i64::MAX);
        let keyframe = keyframe || self.resync;
        self.resync = false;
        self.main.submit(&self.nv12, keyframe, time, &mut self.out)?;
        if let Some(aux) = &mut self.aux {
            aux.submit(&self.nv12_aux, keyframe, time, &mut self.out_aux)?;
        }
        // The picture usually comes out within a few milliseconds; wait
        // for it a little rather than a whole frame.
        let until = Instant::now() + Duration::from_millis(40);
        self.main.collect(&mut self.out, had.0, until)?;
        if let Some(aux) = &mut self.aux {
            aux.collect(&mut self.out_aux, had.1, until)?;
        }
        Ok(self.ready())
    }
}

impl Encoder for MfVideoEncoder {
    fn encode(&mut self, frame: &Frame, keyframe: bool) -> Result<Vec<u8>> {
        self.feed(frame, keyframe).map_err(fail("encoding video"))
    }

    fn pending(&mut self) -> Result<Vec<u8>> {
        self.main.pump(&mut self.out, false).map_err(fail("encoding video"))?;
        if let Some(aux) = &mut self.aux {
            aux.pump(&mut self.out_aux, false).map_err(fail("encoding video"))?;
        }
        Ok(self.ready())
    }

    fn sharpen(&mut self, still: bool) {
        let rate = self.options.rate;
        let qp = match (still, rate) {
            (true, _) => self.options.still_qp,
            (false, Rate::Quality { qp }) => qp,
            (false, Rate::Bitrate(_)) => COARSEST,
        };
        self.main.quantizer(rate, qp);
        if let Some(aux) = &mut self.aux {
            aux.quantizer(rate, qp);
        }
    }

    fn set_qp(&mut self, qp: u8) -> bool {
        let rate = self.options.rate;
        let Rate::Quality { .. } = rate else {
            return false;
        };
        let main = self.main.quantizer(rate, qp);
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
    next_time: i64,
    _runtime: Runtime,
}

// SAFETY: as for `MfEncoder`.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    /// A decoder for `width` by `height` pictures (HEVC and AV1 decoders
    /// want to know).
    fn new(codec: VideoCodec, width: u32, height: u32) -> Result<Self> {
        let runtime = Runtime::start()?;
        let activate = find(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT, subtype(codec), MFVideoFormat_NV12)
            .into_iter()
            .next()
            .ok_or_else(|| PlatformError::Os(format!("this computer has no {codec:?} video decoder")))?;
        // SAFETY: activating and configuring a registered transform.
        unsafe {
            let mft: IMFTransform = activate.ActivateObject().map_err(fail("starting the video decoder"))?;
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let input = video_type(subtype(codec), width, height).map_err(fail("starting the video decoder"))?;
            mft.SetInputType(0, &input, 0).map_err(fail("starting the video decoder"))?;
            let mut decoder = MfDecoder { mft, rows: 0, pitch: 0, next_time: 0, _runtime: runtime };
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
        (self.rows, self.pitch) = nv12_output(&self.mft)?;
        Ok(())
    }

    /// Decodes `data`, handing each picture it completes to `each`; what
    /// it made of the last one.
    fn decode<R>(&mut self, data: &[u8], mut each: impl FnMut(Nv12) -> R) -> windows::core::Result<Option<R>> {
        let sample = sample_of(data, self.next_time)?;
        self.next_time += SECOND / i64::from(FPS);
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

    fn drain<R>(&mut self, each: &mut impl FnMut(Nv12) -> R) -> windows::core::Result<Option<R>> {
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
            last = Some(self.open(&sample, &mut *each)?);
        }
    }

    fn open<R>(&self, sample: &IMFSample, each: impl FnOnce(Nv12) -> R) -> windows::core::Result<R> {
        // SAFETY: the locked buffer holds both NV12 planes at `pitch`.
        unsafe {
            let time = sample.GetSampleTime().ok();
            let buffer = sample.ConvertToContiguousBuffer()?;
            let rows = self.rows as usize;
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
                let mut ptr = std::ptr::null_mut();
                let mut pitch = 0i32;
                two_d.Lock2D(&mut ptr, &mut pitch)?;
                let pitch = pitch.unsigned_abs() as usize;
                let data = std::slice::from_raw_parts(ptr, pitch * rows * 3 / 2);
                let r = each(Nv12 { time, data, pitch, chroma_row: rows });
                two_d.Unlock2D()?;
                return Ok(r);
            }
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize);
            let r = each(Nv12 { time, data, pitch: self.pitch as usize, chroma_row: rows });
            buffer.Unlock()?;
            Ok(r)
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

/// Decodes what [`MfVideoEncoder`] made.
pub(crate) struct MfVideoDecoder {
    format: VideoFormat,
    /// The decoders, made for the size of the pictures arriving.
    made: Option<(MfDecoder, Option<MfDecoder>, u32, u32)>,
    held: [Planes; 2],
}

impl MfVideoDecoder {
    pub fn new(format: VideoFormat) -> Result<Self> {
        // Fails now, rather than at the first picture, if there is none.
        MfDecoder::new(format.codec, 1280, 720)?;
        Ok(MfVideoDecoder { format, made: None, held: Default::default() })
    }

    fn feed(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<Frame>> {
        if self.made.as_ref().is_none_or(|m| (m.2, m.3) != (width, height)) {
            let codec = self.format.codec;
            let aux = if self.format.full_chroma { Some(MfDecoder::new(codec, width, height)?) } else { None };
            self.made = Some((MfDecoder::new(codec, width, height)?, aux, width, height));
            self.held = Default::default();
        }
        let (main, aux, _, _) = self.made.as_mut().expect("just made");
        Self::decode_with(main, aux.as_mut(), &mut self.held, data, width, height).map_err(fail("decoding video"))
    }

    fn decode_with(
        main: &mut MfDecoder,
        aux: Option<&mut MfDecoder>,
        held: &mut [Planes; 2],
        data: &[u8],
        width: u32,
        height: u32,
    ) -> windows::core::Result<Option<Frame>> {
        let Some(aux) = aux else {
            return main.decode(data, |p| {
                let (w, h) = ((width as usize).min(p.pitch), (height as usize).min(p.chroma_row));
                nv12_to_bgra(p.data, p.pitch, p.chroma_row, w as u32, h as u32)
            });
        };
        let bad = || windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG);
        let len = data.first_chunk::<4>().map(|b| u32::from_be_bytes(*b) as usize).ok_or_else(bad)?;
        let (first, second) = data[4..].split_at_checked(len).ok_or_else(bad)?;
        let [a, b] = held;
        std::thread::scope(|scope| {
            let other = scope.spawn(|| aux.decode(second, |p| b.push(p)));
            main.decode(first, |p| a.push(p))?;
            other.join().map_err(|_| invalid_pair())??;
            Ok::<_, windows::core::Error>(())
        })?;
        if a.overflow || b.overflow {
            return Err(invalid_pair());
        }
        // Only fully decoded pairs may be superseded. An unmatched
        // picture stays in its own queue until its counterpart arrives.
        let mut complete = false;
        while let Some((x, y)) = pair(&mut a.queue, &mut b.queue)? {
            a.spare = x;
            b.spare = y;
            complete = true;
        }
        if !complete {
            return Ok(None);
        }
        let (x, y) = (&a.spare, &b.spare);
        let w = (width as usize).min(x.pitch).min(y.pitch) as u32 & !1;
        let h = (height as usize).min(x.row).min(y.row) as u32 & !1;
        Ok(Some(nv12_pair_to_bgra((&x.bytes, x.pitch, x.row), (&y.bytes, y.pitch, y.row), w, h)))
    }
}

impl Decoder for MfVideoDecoder {
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<Frame>> {
        self.feed(data, width, height)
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
