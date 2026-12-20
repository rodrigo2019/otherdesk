//! Negotiate within both displays' limits, then measure the engines actually
//! opened for this stream. No CPU/GPU model lists or synthetic benchmarks.
use super::{Encoder, Request, Screens, Submission, VideoCodec, VideoFormat, VideoOptions, video_for};
use crate::quality::STREAM_PAUSE;
use otherdesk_proto::{
    Acceleration, Adaptive, Chroma, Engine, Fallback, FrameFeedback, FrameRate, StreamLimit, StreamProfile,
    StreamQuality, StreamTuning,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(super) fn ceiling(request: &Request, source: Option<u32>) -> (u32, Option<StreamLimit>) {
    let tuning = request.tuning.unwrap_or_default();
    let wanted = match tuning.fps {
        FrameRate::Fps30 => 30,
        FrameRate::Fps60 => 60,
        FrameRate::Fps90 => 90,
        FrameRate::Fps120 => 120,
        FrameRate::Auto if request.quality == StreamQuality::Saver => 30,
        FrameRate::Auto if matches!(tuning.profile, StreamProfile::Gaming | StreamProfile::Smooth) => 120,
        FrameRate::Auto => 60,
    };
    let hz = |rate: Option<u32>| rate.filter(|&v| v > 1).unwrap_or(60);
    let cap = wanted.min(hz(source)).min(hz(tuning.refresh_hz));
    (cap, (cap < wanted).then_some(StreamLimit::Refresh))
}

#[derive(Default, Clone, Copy)]
pub(super) struct Feedback {
    pub last: Option<FrameFeedback>,
    pub decode: Duration,
    pub samples: u32,
}

struct Observation {
    engine: Engine,
    frame: Submission,
    peer: Feedback,
    acked: Instant,
    resumed: bool,
}

/// One entry per credit, including non-video packets. Invalidating older
/// generations keeps the FIFO positions of their outstanding replies.
#[derive(Default)]
pub(super) struct Credits {
    outstanding: VecDeque<Option<(Submission, Engine, Instant)>>,
    peer: Feedback,
    last_motion_ack: Option<Instant>,
    ready: VecDeque<Observation>,
    still: Option<(Engine, Duration, Feedback)>,
}

impl Credits {
    pub fn can_scroll(&self) -> bool {
        self.peer.last.is_some_and(|v| v.scroll_base && !v.failed)
    }

    pub fn sent(&mut self, at: Instant, frame: Submission, engine: Option<Engine>) {
        self.outstanding.push_back(engine.map(|e| (frame, e, at)));
    }

    pub fn restart(&mut self) {
        self.outstanding.make_contiguous().fill(None);
        self.ready.clear();
        self.still = None;
        self.peer.last = None;
        self.last_motion_ack = None;
    }

    pub fn ack(&mut self, decode: Duration, info: Option<FrameFeedback>) {
        self.ack_at(Instant::now(), decode, info);
    }

    pub(super) fn ack_at(&mut self, now: Instant, decode: Duration, info: Option<FrameFeedback>) {
        let Some(Some((frame, engine, sent))) = self.outstanding.pop_front() else { return };
        self.peer.ack(decode, info);
        if frame.motion || self.peer.last.is_some_and(|f| f.failed) {
            // Carry the gap with its sample: observe may drain several ACKs
            // at once. Neither a slow ACK nor encoder work is idle time.
            let resumed = frame.motion
                && self
                    .last_motion_ack
                    .replace(now)
                    .is_some_and(|last| sent.saturating_duration_since(last).saturating_sub(frame.cost) > STREAM_PAUSE);
            self.ready.push_back(Observation { engine, frame, peer: self.peer, acked: now, resumed });
        } else {
            // Still pictures train nothing; only the latest can raise the rate.
            self.still = Some((engine, frame.cost, self.peer));
        }
    }

    pub fn observe(&mut self, policy: &mut Policy, format: VideoFormat) -> Option<Fallback> {
        if let Some((engine, cost, peer)) = self.still.take() {
            policy.still(format, engine, cost, &peer);
        }
        while let Some(Observation { engine, frame, peer, acked, resumed }) = self.ready.pop_front() {
            if resumed {
                // Keep proven engine headroom, but don't join two short
                // bursts into a sustained overload or a codec trial.
                policy.slow = 0;
                policy.trial = Trial::default();
            }
            if frame.motion && peer.last.is_some_and(|v| v.format == format && !v.failed) {
                policy.record(engine, frame, peer.decode, acked);
            }
            if let Some(why) = policy.observe(format, engine, frame.cost, &peer) {
                return Some(why);
            }
        }
        None
    }
}

impl Feedback {
    pub fn ack(&mut self, decode: Duration, feedback: Option<FrameFeedback>) {
        if let Some(info) = feedback {
            self.last = Some(info);
        }
        self.decode = decode;
        self.samples = self.samples.wrapping_add(1);
    }
}

/// Compare the same window of slow frames by attainable cadence first,
/// then by processing cost when both paths would run at the same rate.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Trial {
    period: Duration,
    cost: Duration,
}

/// Encoder work and exclusive waits, not time in acquisition, pacing or ACK queues.
/// Keep a rolling window: Flow may already be pacing down and interrupting
/// the run of consecutive slow samples used to compare formats.
const WINDOW: usize = 12;
/// Frames within budget that lift the rate above 60 fps, and how many of
/// them one frame over budget takes back before that.
const PROMOTE: u8 = 6;
const MISS: u8 = 3;
/// After motion lowered the rate, or last moved too slowly for a faster
/// one, still pictures don't raise it again for this long.
const STILL_TRUST: Duration = Duration::from_secs(10);

/// For this long after motion resumes from a pause the encoder's clocks
/// are still coming up, and its pictures take up to several times as long:
/// no evidence that software would do better.
const WAKING: Duration = Duration::from_millis(250);

#[derive(Default)]
struct LocalCosts {
    samples: [Duration; WINDOW],
    total: [Duration; WINDOW],
    count: usize,
    last: Option<Instant>,
    resumed: Option<Instant>,
}

impl LocalCosts {
    fn record(&mut self, now: Instant, work: Duration, total: Duration) {
        self.record_after(WAKING, now, work, total);
    }

    fn record_after(&mut self, waking: Duration, now: Instant, work: Duration, total: Duration) {
        if self.last.replace(now).is_some_and(|last| now.duration_since(last) > STREAM_PAUSE) {
            self.count = 0;
            self.resumed = Some(now);
        }
        if self.resumed.is_some_and(|t| now.duration_since(t) < waking) {
            return;
        }
        self.samples[self.count % WINDOW] = work;
        self.total[self.count % WINDOW] = total;
        self.count += 1;
    }

    // Ignore the worst spike, including one-off driver/scheduler stalls.
    fn mean(mut costs: [Duration; WINDOW]) -> Duration {
        costs.sort_unstable();
        costs[1..WINDOW - 1].iter().sum::<Duration>() / (WINDOW - 2) as u32
    }
}

struct SoftwareTrial {
    previous: VideoOptions,
    cost: Duration,
    fallback: Option<Fallback>,
    until: Instant,
    published: bool,
}

struct Promotion {
    software: VideoOptions,
    previous: VideoOptions,
}

pub(super) struct Policy {
    tuning: StreamTuning,
    options: Vec<VideoOptions>,
    automatic: bool,
    compare_simple: bool,
    pub fps: u32,
    pub limit: Option<StreamLimit>,
    pub fallback: Option<Fallback>,
    measured: u32,
    fast: u8,
    ninety: u8,
    slow: u8,
    retries: u8,
    trial: Trial,
    best: Option<(VideoOptions, Trial)>,
    ranked: Vec<(VideoOptions, Trial)>,
    // Failed opens can be rate-specific. An intervening encoder may open
    // and then fail, so the 60 Hz pass must outlive a single call to open.
    lower_best: Option<(VideoOptions, Trial, Option<Promotion>)>,
    lower_ranked: Vec<(VideoOptions, Trial)>,
    opened: Option<VideoOptions>,
    local: LocalCosts,
    allow_trial: bool,
    attempted: Option<VideoOptions>,
    failed_software: Option<VideoOptions>,
    alternate: Option<VideoOptions>,
    testing: Option<SoftwareTrial>,
    proven_software: Option<Promotion>,
    rescue: Option<VideoOptions>,
    recovery: Option<(VideoOptions, Acceleration)>,
    lazy_software: bool,
    // When motion last lowered the rate.
    lowered: Option<Instant>,
}

impl Policy {
    pub fn new(request: &Request, source: Option<u32>) -> Self {
        let tuning = request.tuning.unwrap_or_default();
        let (fps, limit) = ceiling(request, source);
        let mut codecs = Vec::new();
        for &codec in &request.codecs {
            if !codecs.contains(&codec) {
                codecs.push(codec);
            }
        }
        let (mut options, _) = video_for(request.quality, &codecs);
        let simple = tuning.chroma == Chroma::Subsampled
            || (tuning.chroma == Chroma::Auto
                && matches!(tuning.profile, StreamProfile::Gaming | StreamProfile::Smooth));
        if request.tuning.is_some() {
            options.retain(|v| codecs.contains(&v.format.codec));
            options.sort_by_key(|v| {
                (
                    v.format.codec != VideoCodec::Lossless,
                    v.format.full_chroma == simple,
                    tuning.preferred.is_some_and(|c| c != v.format.codec),
                )
            });
        }
        let automatic = request.tuning.is_some()
            && tuning.chroma == Chroma::Auto
            && tuning.profile == StreamProfile::Automatic
            && request.adaptive != Some(Adaptive::Off)
            && request.quality == StreamQuality::Max;
        let fallback = (request.quality == StreamQuality::Lossless && !codecs.contains(&VideoCodec::Lossless))
            .then_some(Fallback::Lossless);
        Self {
            tuning,
            options,
            automatic,
            compare_simple: simple && tuning.preferred.is_none() && request.quality != StreamQuality::Lossless,
            fps,
            limit,
            fallback,
            measured: 0,
            fast: 0,
            ninety: 0,
            slow: 0,
            retries: 0,
            trial: Trial::default(),
            best: None,
            ranked: Vec::new(),
            lower_best: None,
            lower_ranked: Vec::new(),
            opened: None,
            local: LocalCosts::default(),
            allow_trial: request.tuning.is_some()
                && tuning.acceleration == Acceleration::Auto
                && tuning.preferred.is_none_or(|c| c == VideoCodec::H264)
                && tuning.chroma != Chroma::Full
                && request.quality != StreamQuality::Lossless,
            attempted: None,
            failed_software: None,
            alternate: None,
            testing: None,
            proven_software: None,
            rescue: None,
            recovery: None,
            lazy_software: false,
            lowered: None,
        }
    }

    pub fn open(&mut self, screens: &dyn Screens, w: u32, h: u32) -> crate::Result<Box<dyn Encoder>> {
        let mut error = None;
        if let Some((v, acceleration)) = self.recovery.take() {
            match screens.encoder_with(w, h, &v, acceleration, self.fps) {
                Ok(enc) if Self::replacement(&*enc, v, acceleration) => {
                    self.opened = Some(v);
                    return Ok(enc);
                }
                Ok(_) => error = Some(otherdesk_platform::PlatformError::Unsupported),
                Err(e) => error = Some(e),
            }
            self.discard(v, Fallback::Encoder);
        }
        let mut deferred: Vec<(bool, VideoOptions)> = Vec::new();
        let mut last_resort = None;
        let mut mixed = false;
        // Drop rejected instances before trying another: some devices
        // support only one hardware session at a time.
        for &v in &self.options {
            if self.compare_simple && v.format.full_chroma && (!deferred.is_empty() || self.best.is_some()) {
                break;
            }
            // A viable quality-mode candidate must not be bypassed by
            // the last-resort bitrate option for the very same format.
            if deferred.iter().any(|(_, prior)| prior.format == v.format) {
                last_resort = Some(v);
                continue;
            }
            match screens.encoder_with(w, h, &v, self.tuning.acceleration, self.fps) {
                Ok(e) => {
                    let engine = e.engine();
                    if self.tuning.acceleration == Acceleration::Auto
                        && v.format.codec != VideoCodec::Lossless
                        && (engine == Engine::Mixed
                            || (engine == Engine::Software
                                && self.tuning.preferred.is_none()
                                && (self.automatic || self.compare_simple)))
                        && self.tuning.chroma != Chroma::Full
                    {
                        mixed |= engine == Engine::Mixed;
                        deferred.push((engine == Engine::Mixed, v));
                        continue;
                    }
                    self.selected(v, mixed);
                    return Ok(e);
                }
                Err(e) => error = Some(e),
            }
        }
        deferred.sort_by_key(|v| v.0);
        for v in deferred.into_iter().map(|(_, v)| v).chain(last_resort) {
            match screens.encoder_with(w, h, &v, self.tuning.acceleration, self.fps) {
                Ok(e) => {
                    self.selected(v, mixed && e.engine() != Engine::Mixed);
                    return Ok(e);
                }
                Err(e) => error = Some(e),
            }
        }
        // A slow but usable path is better than losing the session when a
        // candidate only advertised by the other end cannot be opened here.
        if let Some((v, score)) = self.best.take() {
            self.compare_simple = false;
            self.retries = self.retry_limit();
            self.options.push(v);
            self.opened = Some(v);
            // Auto may still have the slower hardware cached. Only this
            // exact, measured winner gets the local software override.
            if self.proven_software.as_ref().is_some_and(|p| p.software == v)
                && let Ok(enc) = screens.encoder_with(w, h, &v, Acceleration::Disabled, self.fps)
                && Self::replacement(&*enc, v, Acceleration::Disabled)
            {
                return Ok(enc);
            }
            let proven = self.proven_software.take().filter(|p| p.software == v);
            match screens.encoder_with(w, h, &v, self.tuning.acceleration, self.fps) {
                Ok(enc) => return Ok(enc),
                Err(e) => error = Some(e),
            }
            // Remove the winner's duplicate in ranked before reserving it.
            self.discard(v, Fallback::Encoder);
            if self.fps > 60 {
                self.lower_best = Some((v, score, proven));
            }
        }
        if !self.compare_simple {
            // A ranked path can still be usable after the winner breaks.
            // Consume even failed opens so a later error cannot cycle back.
            self.ranked.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
            while let Some((v, score)) = self.ranked.pop() {
                match screens.encoder_with(w, h, &v, self.tuning.acceleration, self.fps) {
                    Ok(enc) if self.failed_software == Some(v) && enc.engine() == Engine::Software => continue,
                    Ok(enc) => {
                        self.opened = Some(v);
                        return Ok(enc);
                    }
                    Err(e) => {
                        error = Some(e);
                        if self.fps > 60 {
                            self.lower_ranked.push((v, score));
                        }
                    }
                }
            }
        }
        if self.fps > 60 {
            if let Some((v, score, proven)) = self.lower_best.take() {
                self.best = Some((v, score));
                self.proven_software = proven;
            }
            self.ranked.extend(self.lower_ranked.drain(..).rev());
            self.fps = 60;
            self.limit = Some(StreamLimit::Engine);
            return self.open(screens, w, h);
        }
        Err(error.map_or(crate::Error::Protocol, Into::into))
    }

    // A fresh hardware transform reports Unknown until it produces output.
    // A known software transform is not a recovery from a software failure.
    fn replacement(enc: &dyn Encoder, v: VideoOptions, acceleration: Acceleration) -> bool {
        enc.format() == v.format
            && match acceleration {
                Acceleration::Disabled => enc.engine() == Engine::Software,
                Acceleration::Auto => matches!(enc.engine(), Engine::Hardware | Engine::Unknown),
            }
    }

    fn selected(&mut self, options: VideoOptions, mixed: bool) {
        self.opened = Some(options);
        let format = options.format;
        if self.automatic && !format.full_chroma && self.tuning.preferred.is_none() {
            self.compare_simple = true;
        }
        if self.fallback.is_none() && format.codec != VideoCodec::Lossless {
            self.fallback = if self.options.first().is_some_and(|v| v.format.codec == VideoCodec::Lossless) {
                Some(Fallback::Lossless)
            } else if mixed {
                Some(Fallback::Mixed)
            } else if self.tuning.preferred.is_some_and(|c| c != format.codec) {
                Some(Fallback::Codec)
            } else if self.options.first().is_some_and(|v| v.format.full_chroma != format.full_chroma) {
                Some(Fallback::Chroma)
            } else {
                None
            };
        }
    }

    fn retry_limit(&self) -> u8 {
        // Three single-stream codecs, including a return to the best.
        // Automatic can also start with one full-chroma attempt.
        3 + u8::from(self.automatic)
    }

    /// Throughput ranking skips duplicate formats, not operational fallbacks.
    /// Consume each remaining option once. Only a decoder rejection rules out
    /// both rate controls of the same wire format.
    fn discard(&mut self, failed: VideoOptions, why: Fallback) -> bool {
        let rejected = |v: &VideoOptions| *v == failed || (why == Fallback::Decoder && v.format == failed.format);
        self.options.retain(|v| !rejected(v));
        self.ranked.retain(|(v, _)| !rejected(v));
        self.lower_ranked.retain(|(v, _)| !rejected(v));
        if self.lower_best.as_ref().is_some_and(|(v, _, _)| rejected(v)) {
            self.lower_best = None;
        }
        if self.best.is_some_and(|(v, _)| rejected(&v)) {
            self.best = None;
        }
        if self.alternate.as_ref().is_some_and(rejected) {
            self.alternate = None;
        }
        !self.options.is_empty()
            || self.best.is_some()
            || (!self.compare_simple && !self.ranked.is_empty())
            || self.lower_best.is_some()
            || !self.lower_ranked.is_empty()
    }

    pub fn published(&mut self) {
        if let Some(trial) = &mut self.testing {
            trial.published = true;
        }
        // A rollback is provisional until the replacement produces a packet.
        self.rescue = None;
    }

    pub fn encoder_failed(&mut self, enc: &dyn Encoder) -> bool {
        if enc.engine() == Engine::Software && enc.format() == VideoFormat::default() {
            self.attempted = self.opened;
            self.failed_software = self.opened;
        }
        self.retry(enc.format(), Fallback::Encoder)
    }

    pub fn retry(&mut self, format: VideoFormat, why: Fallback) -> bool {
        // Backend recovery is independent of the format ranking budget.
        // Never resume an old prediction chain after publishing software.
        let active = self.opened.filter(|v| v.format == format);
        let remaining = if why == Fallback::Decoder { active.map(|v| self.discard(v, why)) } else { None };
        if let Some(software) = self.rescue.take()
            && why == Fallback::Encoder
            && let Some(v) = active
        {
            self.discard(v, why);
            self.recovery = Some((software, Acceleration::Disabled));
            self.fallback = Some(why);
            return true;
        }
        if let Some(old) = self.testing.take() {
            self.recovery = Some((old.previous, Acceleration::Auto));
            self.fallback = old.fallback;
            return true;
        }
        if let Some(v) = active.filter(|_| format == VideoFormat::default()) {
            if why != Fallback::Throughput
                && let Some(promotion) = self.proven_software.take_if(|p| p.software == v)
            {
                self.recovery = Some((promotion.previous, Acceleration::Auto));
                self.fallback = Some(why);
                return true;
            }
            if why == Fallback::Encoder && self.tuning.acceleration == Acceleration::Auto && self.attempted != Some(v) {
                self.attempted = Some(v);
                self.recovery = Some((v, Acceleration::Disabled));
                self.fallback = Some(why);
                return true;
            }
        }
        if let Some(v) = active
            && matches!(why, Fallback::Encoder | Fallback::Decoder)
        {
            self.fallback = Some(why);
            self.reset_samples();
            return remaining.unwrap_or_else(|| self.discard(v, why));
        }
        if self.retries >= self.retry_limit() {
            return false;
        }
        let opened = active.or_else(|| self.options.iter().find(|v| v.format == format).copied());
        let trial = why == Fallback::Throughput && self.compare_simple && !format.full_chroma;
        if trial {
            let Some(v) = opened else { return false };
            // The format ranking can finish its eight samples before the
            // local window fills. Keep H.264 as a software candidate only
            // if the winning hardware path also proves locally overloaded.
            if format == VideoFormat::default() && self.local.count >= 8 {
                self.alternate = Some(v);
            }
            if self.best.is_none_or(|(_, score)| self.trial < score) {
                self.best = Some((v, self.trial));
            }
            self.ranked.push((v, self.trial));
            if let Some(&bitrate) = self.options.iter().find(|option| {
                option.format == format && **option != v && matches!(option.rate, otherdesk_platform::Rate::Bitrate(_))
            }) {
                self.ranked.push((bitrate, Trial { period: Duration::MAX, cost: Duration::MAX }));
            }
            self.options.retain(|v| v.format != format && !v.format.full_chroma);
            if self.options.is_empty() && self.best.is_some_and(|(best, _)| best.format == format) {
                // We are already on the fastest usable path. Keep the chain.
                self.options.push(v);
                self.best = None;
                self.compare_simple = false;
                return false;
            }
        } else {
            if self.best.is_none() && !self.options.iter().any(|v| v.format != format) {
                return false;
            }
            if matches!(why, Fallback::Throughput | Fallback::Mixed) {
                // A mixed engine was rejected immediately, not measured.
                let reserve = if why == Fallback::Mixed {
                    Trial { period: Duration::MAX, cost: Duration::MAX }
                } else {
                    self.trial
                };
                self.best = opened.map(|v| (v, reserve));
            }
            self.options.retain(|v| v.format != format);
        }
        let full = self.tuning.chroma == Chroma::Full;
        self.options.sort_by_key(|v| (v.format.full_chroma != full, v.format.codec != VideoCodec::H264));
        self.retries += 1;
        self.fallback = Some(why);
        self.reset_samples();
        true
    }

    pub fn reset_samples(&mut self) {
        self.fast = 0;
        self.ninety = 0;
        self.slow = 0;
        self.trial = Trial::default();
        self.local = LocalCosts { last: self.local.last, ..LocalCosts::default() };
    }

    fn candidate(&self) -> Option<VideoOptions> {
        let opened = self.opened?;
        if opened.format == VideoFormat::default() {
            Some(opened)
        } else if !self.compare_simple && !opened.format.full_chroma {
            self.alternate
        } else {
            None
        }
    }

    fn record(&mut self, engine: Engine, frame: Submission, decode: Duration, now: Instant) {
        if !self.allow_trial || self.candidate().is_none() || frame.unmeasured_readback || frame.local.is_zero() {
            return;
        }
        if self.testing.is_none() && engine == Engine::Software {
            self.attempted = self.opened;
        }
        if (self.attempted.is_none() && engine == Engine::Hardware)
            || (self.testing.is_some() && engine == Engine::Software)
        {
            // Only encoder pressure can trigger a trial. Include preparation
            // in the comparison, and decoder work when changing codecs.
            let mut total = frame.local + frame.prepare;
            let baseline = self.testing.as_ref().map(|t| t.previous).or(self.opened);
            if baseline.is_some_and(|v| v.format != VideoFormat::default()) {
                total = total.max(decode);
            }
            self.local.record(now, frame.local, total);
        }
    }

    /// Keep deferred capture preparation comparable to the texture path.
    pub fn lazy_capture(&self) -> bool {
        self.lazy_software
            && self.opened == self.attempted
            && (self.testing.is_some() || self.proven_software.is_some())
    }

    /// Try H.264 software once without changing the viewer's preferences
    /// or the acceleration of other formats. A failed open changes no chain.
    pub fn try_software(
        &mut self,
        screens: &dyn Screens,
        encoder: &mut Box<dyn Encoder>,
        size: (u32, u32),
        limit: Option<StreamLimit>,
        now: Instant,
    ) -> bool {
        if !self.allow_trial || self.attempted.is_some() || self.local.count == 0 {
            return false;
        }
        if !matches!(limit, None | Some(StreamLimit::Encoder))
            || self.local.last.is_none_or(|last| now.duration_since(last) > STREAM_PAUSE)
        {
            // Forget the costs, not when the last came: the next is after a pause.
            self.local = LocalCosts { last: self.local.last, ..LocalCosts::default() };
            return false;
        }
        if self.local.count < WINDOW || encoder.engine() != Engine::Hardware {
            return false;
        }
        // Missing a 90/120 Hz deadline isn't evidence a 60 Hz software
        // encoder could do better. Never use the already reduced Flow rate.
        let budget = Duration::from_secs(1) / self.fps.min(60);
        let slow = self.local.samples.iter().filter(|&&d| d > budget).count();
        if slow < WINDOW / 2 && !(limit == Some(StreamLimit::Encoder) && slow >= 3) {
            return false;
        }
        if LocalCosts::mean(self.local.samples) <= budget {
            return false;
        }
        let Some(previous) = self.opened.filter(|v| v.format == encoder.format()) else { return false };
        let Some(v) = self.candidate() else { return false };
        self.attempted = Some(v);
        let Ok(sw) = screens.encoder_with(size.0, size.1, &v, Acceleration::Disabled, self.fps) else {
            return false;
        };
        if !Self::replacement(&*sw, v, Acceleration::Disabled) {
            return false;
        }
        self.lazy_software = encoder.accepts_texture();
        *encoder = sw;
        self.opened = Some(v);
        self.testing = Some(SoftwareTrial {
            previous,
            cost: LocalCosts::mean(self.local.total),
            fallback: self.fallback,
            until: now + Duration::from_secs(2),
            published: false,
        });
        self.fallback = Some(Fallback::Throughput);
        true
    }

    /// Check the deadline before accepting even a full batch of late ACKs.
    pub fn rollback_due(&mut self, now: Instant) -> bool {
        let Some(old) = &self.testing else { return false };
        if now >= old.until {
            return true;
        }
        if self.local.count < WINDOW {
            return false;
        }
        if LocalCosts::mean(self.local.total) > old.cost - old.cost / 10 {
            return true;
        }
        self.proven_software = self.opened.map(|software| Promotion { software, previous: old.previous });
        self.testing = None;
        false
    }

    /// A slow but working software stream must survive an unavailable
    /// replacement. In particular, Auto may only have software left.
    pub fn rollback(&mut self, screens: &dyn Screens, encoder: &mut Box<dyn Encoder>, size: (u32, u32)) -> bool {
        let Some(old) = self.testing.take() else { return false };
        let v = old.previous;
        let Ok(next) = screens.encoder_with(size.0, size.1, &v, Acceleration::Auto, self.fps) else {
            return false;
        };
        if !Self::replacement(&*next, v, Acceleration::Auto) {
            return false;
        }
        if old.published {
            self.rescue = self.opened;
        }
        *encoder = next;
        self.opened = Some(v);
        self.fallback = old.fallback;
        true
    }

    /// One observation per fresh ACK. A lone keyframe spike is not a
    /// reason to lower chroma; sustained overload on either end can be.
    pub fn observe(
        &mut self,
        format: VideoFormat,
        engine: Engine,
        encode: Duration,
        rx: &Feedback,
    ) -> Option<Fallback> {
        let peer = rx.last.filter(|v| v.format == format)?;
        if peer.failed {
            return Some(Fallback::Decoder);
        }
        if self.testing.is_some() || self.measured == rx.samples || encode.is_zero() || rx.decode.is_zero() {
            return None;
        }
        self.measured = rx.samples;
        let cost = encode.max(rx.decode);
        let mixed = engine == Engine::Mixed || peer.decoder == Engine::Mixed;
        let budget = Duration::from_secs(1) / self.fps;
        let accelerated = engine == Engine::Hardware && peer.decoder == Engine::Hardware;
        // Promote with the same jitter allowance Flow uses to slow down.
        // A rare outlier costs some progress, not the whole count.
        let fits = |budget: Duration| cost <= budget + (budget / 8).min(Duration::from_millis(2));
        let promote = |count: u8, fast: bool, give_up: bool| {
            if give_up {
                0
            } else if fast {
                count.saturating_add(1)
            } else if count < PROMOTE {
                count.saturating_sub(MISS)
            } else {
                count
            }
        };
        let fast = accelerated && fits(Duration::from_secs(1) / 90);
        let (was_fast, was_ninety) = (self.fast >= PROMOTE, self.ninety >= PROMOTE);
        self.ninety = promote(self.ninety, fast, !fast && (self.slow >= 7 || !accelerated));
        let trial = self.compare_simple && !format.full_chroma;
        let software = [engine, peer.decoder].contains(&Engine::Software);
        if cost > budget || (trial && (software || mixed) && self.tuning.acceleration == Acceleration::Auto) {
            self.slow = self.slow.saturating_add(1);
            let hz = if accelerated && cost <= Duration::from_secs(1) / 90 { 90 } else { 60 };
            let period = cost.max(Duration::from_secs(1) / self.fps.min(hz));
            self.trial.period = self.trial.period.saturating_add(period);
            self.trial.cost = self.trial.cost.saturating_add(cost);
        } else {
            self.slow = 0;
            self.trial = Trial::default();
        }
        if self.automatic && format.full_chroma && (mixed || self.slow >= 8) {
            self.lowered = Some(Instant::now());
            return Some(if mixed { Fallback::Mixed } else { Fallback::Throughput });
        }
        // Sustained frames over the exact budget outweigh the allowance.
        self.fast = promote(self.fast, accelerated && fits(budget), self.slow >= 8 || !accelerated);
        // Lowered, or still moving too slowly for a faster rate (a few
        // slow frames in a row, not the odd one as motion starts): still
        // pictures prove nothing until motion has been away a while.
        if (was_fast && self.fast < PROMOTE)
            || (was_ninety && self.ninety < PROMOTE)
            || (self.fast < PROMOTE && self.slow >= MISS)
        {
            self.lowered = Some(Instant::now());
        }
        if self.slow >= 8 && trial && self.retries < self.retry_limit() {
            return Some(Fallback::Throughput);
        }
        None
    }

    /// A still picture both ends handled in hardware within the budget
    /// counts towards the faster rates, so motion starts at the fastest
    /// rate the stream allows, never at 60 climbing up while the first
    /// frames of an animation go by. Codecs run faster at a faster rate
    /// (their clocks follow the load), so only motion can tell whether a
    /// rate holds: eight slow moving frames in a row lower it again, and
    /// then still pictures prove nothing for a while.
    pub fn still(&mut self, format: VideoFormat, engine: Engine, encode: Duration, rx: &Feedback) {
        let Some(peer) = rx.last.filter(|v| v.format == format && !v.failed) else { return };
        if self.testing.is_some() || self.measured == rx.samples || encode.is_zero() || rx.decode.is_zero() {
            return;
        }
        self.measured = rx.samples;
        if engine != Engine::Hardware || peer.decoder != Engine::Hardware {
            return;
        }
        if self.lowered.is_some_and(|t| t.elapsed() < STILL_TRUST) {
            return;
        }
        let cost = encode.max(rx.decode);
        if cost <= Duration::from_secs(1) / 90 {
            self.ninety = self.ninety.saturating_add(1).min(PROMOTE);
        }
        if cost <= Duration::from_secs(1) / self.fps {
            self.fast = self.fast.saturating_add(1).min(PROMOTE);
        }
    }

    pub fn effective(&self) -> u32 {
        if self.fast >= PROMOTE {
            self.fps
        } else if self.ninety >= PROMOTE {
            self.fps.min(90)
        } else {
            self.fps.min(60)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otherdesk_platform::{Capture, Decoder, DesktopId, Frame, InputInjector, PlatformError, Result, Viewer};
    use std::sync::{Arc, Mutex};

    impl Policy {
        fn completed(&mut self, engine: Engine, local: Duration, now: Instant) {
            self.record(engine, Submission { motion: true, local, ..Default::default() }, Duration::ZERO, now);
        }
    }

    fn request(profile: StreamProfile) -> Request {
        Request {
            most: (1920, 1080),
            quality: StreamQuality::Max,
            in_flight: 2,
            codecs: vec![VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Lossless],
            match_screen: false,
            sound: None,
            places: false,
            adaptive: Some(Adaptive::Detail),
            tuning: Some(StreamTuning { profile, refresh_hz: Some(120), ..Default::default() }),
        }
    }

    #[derive(Default)]
    struct Engines {
        software_h264: bool,
        no_quality: bool,
        fail_reopen: bool,
        no_software: bool,
        auto_ceiling: Option<u32>,
        unavailable: Vec<VideoCodec>,
        opened: Mutex<Vec<(VideoOptions, Acceleration, u32)>>,
    }
    struct Video(VideoFormat, bool);
    impl Encoder for Video {
        fn encode(&mut self, _: &Frame, _: bool) -> Result<Vec<u8>> {
            unreachable!()
        }
        fn format(&self) -> VideoFormat {
            self.0
        }
        fn engine(&self) -> Engine {
            match (self.0.codec, self.0.full_chroma) {
                (VideoCodec::H264, true) => Engine::Mixed,
                (VideoCodec::H264, false) if self.1 => Engine::Software,
                (VideoCodec::Hevc, true) => Engine::Software,
                _ => Engine::Hardware,
            }
        }
    }

    impl Screens for Engines {
        fn encoder_with(
            &self,
            w: u32,
            h: u32,
            v: &VideoOptions,
            acceleration: Acceleration,
            fps: u32,
        ) -> Result<Box<dyn Encoder>> {
            let mut calls = self.opened.lock().unwrap();
            if self.fail_reopen && calls.contains(&(*v, acceleration, fps)) {
                calls.push((*v, acceleration, fps));
                return Err(PlatformError::Unsupported);
            }
            calls.push((*v, acceleration, fps));
            if self.unavailable.contains(&v.format.codec) {
                return Err(PlatformError::Unsupported);
            }
            if self.no_quality && matches!(v.rate, otherdesk_platform::Rate::Quality { .. }) {
                return Err(PlatformError::Unsupported);
            }
            if acceleration == Acceleration::Disabled {
                if self.no_software {
                    return Err(PlatformError::Unsupported);
                }
                return Ok(Box::new(Video(v.format, true)));
            }
            if self.auto_ceiling.is_some_and(|limit| fps > limit) {
                return Err(PlatformError::Unsupported);
            }
            self.encoder(w, h, v)
        }

        fn encoder(&self, _: u32, _: u32, options: &VideoOptions) -> Result<Box<dyn Encoder>> {
            Ok(Box::new(Video(options.format, self.software_h264)))
        }
        fn capture(&self, _: Option<usize>) -> Result<Box<dyn Capture>> {
            Err(PlatformError::Unsupported)
        }
        fn decoder(&self, _: VideoFormat) -> Result<Box<dyn Decoder>> {
            Err(PlatformError::Unsupported)
        }
        fn viewer(&self, _: &str, _: Option<&DesktopId>) -> Result<Arc<dyn Viewer>> {
            Err(PlatformError::Unsupported)
        }
        fn injector(&self) -> Result<Box<dyn InputInjector>> {
            Err(PlatformError::Unsupported)
        }
    }

    #[test]
    fn accelerated_single_beats_mixed_dual_without_overriding_manual_chroma_or_lossless() {
        let mut r = request(StreamProfile::Automatic);
        let mut policy = Policy::new(&r, Some(60));
        let screens = Engines::default();
        let choice = policy.open(&screens, 1920, 1080).unwrap();
        assert_eq!(choice.format(), VideoFormat::default());
        assert_eq!(policy.fallback, Some(Fallback::Mixed));
        r.tuning.as_mut().unwrap().chroma = Chroma::Full;
        assert!(Policy::new(&r, Some(60)).open(&screens, 1920, 1080).unwrap().format().full_chroma);
        r.quality = StreamQuality::Lossless;
        r.tuning.as_mut().unwrap().chroma = Chroma::Subsampled;
        assert_eq!(Policy::new(&r, Some(60)).options[0].format.codec, VideoCodec::Lossless);
        r.codecs.retain(|c| *c != VideoCodec::Lossless);
        assert_eq!(Policy::new(&r, Some(60)).fallback, Some(Fallback::Lossless));
    }

    #[test]
    fn motion_profiles_try_accelerated_alternatives_unless_the_codec_was_chosen() {
        let screens = Engines { software_h264: true, ..Default::default() };
        for profile in [StreamProfile::Smooth, StreamProfile::Gaming] {
            let mut r = request(profile);
            let choose = |r: &Request| Policy::new(r, Some(120)).open(&screens, 1920, 1080).unwrap().format();
            assert_eq!(choose(&r), VideoFormat { codec: VideoCodec::Hevc, full_chroma: false });
            r.tuning.as_mut().unwrap().preferred = Some(VideoCodec::H264);
            assert_eq!(choose(&r), VideoFormat::default());
        }
    }

    #[test]
    fn slow_h264_can_try_software_once_with_the_exact_options_that_opened() {
        use super::super::{FromWatcher, Submission};

        for (preferred, no_quality) in [(false, false), (true, false), (true, true)] {
            let screens = Engines { no_quality, ..Default::default() };
            let mut r = request(StreamProfile::Smooth);
            if preferred {
                r.tuning.as_mut().unwrap().preferred = Some(VideoCodec::H264);
            } else {
                r.codecs = vec![VideoCodec::H264];
            }
            let mut policy = Policy::new(&r, Some(60));
            let mut enc = policy.open(&screens, 1920, 1080).unwrap();
            let format = enc.format();
            let peer = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
            let from = FromWatcher::default();
            let ms = Duration::from_millis(1);
            let now = Instant::now();
            let send = |engine, cost| {
                let frame = Submission { motion: true, cost, local: cost, ..Default::default() };
                from.sent(now, 1024, frame, Some(engine));
            };
            let ack = |policy: &mut Policy, feedback| {
                from.credits().ack(ms, Some(feedback));
                from.flow().ack(now + ms, ms, false);
                if let Some(why) = from.credits().observe(policy, format) {
                    assert!(!policy.retry(format, why));
                }
            };
            for _ in 0..WINDOW {
                send(enc.engine(), 24 * ms);
                ack(&mut policy, peer);
            }
            send(enc.engine(), 30 * ms);
            assert!(policy.try_software(&screens, &mut enc, r.most, None, Instant::now()));
            from.new_generation(&mut policy);
            assert_eq!((enc.engine(), enc.format()), (Engine::Software, format));
            assert_eq!(from.flow().in_flight(), 1);
            ack(&mut policy, FrameFeedback { failed: true, ..peer });
            assert_eq!(from.flow().in_flight(), 0);
            for _ in 0..WINDOW {
                send(enc.engine(), 9 * ms);
                ack(&mut policy, peer);
            }
            assert!(!policy.rollback_due(now + Duration::from_secs(1)));
            assert!(!policy.rollback_due(now + Duration::from_secs(3)));
            assert_eq!(policy.fallback, Some(Fallback::Throughput));
            assert_eq!(policy.tuning, r.tuning.unwrap());
            let calls = screens.opened.lock().unwrap();
            let &(opened, acceleration, fps) = calls.last().unwrap();
            assert_eq!((acceleration, fps), (Acceleration::Disabled, 60));
            assert_eq!(opened, calls[calls.len() - 2].0);
            assert_eq!(opened == VideoOptions::default(), no_quality);
            drop(calls);
            assert!(policy.encoder_failed(&*enc));
            enc = policy.open(&screens, 1920, 1080).unwrap();
            assert_eq!(enc.engine(), Engine::Hardware);
            assert_eq!(screens.opened.lock().unwrap().last(), Some(&(opened, Acceleration::Auto, fps)));
            if !preferred {
                // The ranker skipped Bitrate, not a second Quality trial.
                assert!(policy.encoder_failed(&*enc));
                enc = policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(policy.opened, Some(VideoOptions::default()));
                assert!(policy.encoder_failed(&*enc));
                enc = policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(enc.engine(), Engine::Software);
                assert!(!policy.encoder_failed(&*enc));
                assert_eq!(screens.opened.lock().unwrap().len(), 5);
            }
        }
    }

    #[test]
    fn a_failed_or_slower_software_trial_reopens_a_clean_encoder_once() {
        for outcome in ["open", "encode", "decode", "timeout", "slower", "tie"] {
            let screens = Engines { no_software: outcome == "open", ..Default::default() };
            let mut r = request(StreamProfile::Smooth);
            r.codecs = vec![VideoCodec::H264];
            let mut policy = Policy::new(&r, Some(60));
            let mut enc = policy.open(&screens, 1920, 1080).unwrap();
            let now = Instant::now();
            let train = |p: &mut Policy, engine, cost| {
                for _ in 0..WINDOW {
                    p.completed(engine, Duration::from_millis(cost), now);
                }
            };
            train(&mut policy, enc.engine(), 24);
            let started = policy.try_software(&screens, &mut enc, r.most, Some(StreamLimit::Encoder), now);
            assert_eq!(started, outcome != "open");
            if started {
                policy.reset_samples();
                match outcome {
                    "encode" => assert!(policy.retry(enc.format(), Fallback::Encoder)),
                    "decode" => assert!(policy.retry(enc.format(), Fallback::Decoder)),
                    "timeout" => {
                        train(&mut policy, enc.engine(), 5);
                        assert!(policy.rollback_due(now + Duration::from_secs(3)));
                        assert!(policy.proven_software.is_none());
                    }
                    _ => {
                        train(&mut policy, enc.engine(), if outcome == "tie" { 23 } else { 30 });
                        assert!(policy.rollback_due(now));
                    }
                }
                if matches!(outcome, "encode" | "decode") {
                    enc = policy.open(&screens, 1920, 1080).unwrap();
                } else {
                    assert!(policy.rollback(&screens, &mut enc, r.most));
                }
                policy.reset_samples();
            }
            assert_eq!(enc.engine(), Engine::Hardware);
            assert_eq!(policy.fallback, None);
            train(&mut policy, enc.engine(), 40);
            assert!(!policy.try_software(&screens, &mut enc, r.most, None, now));
            let calls = screens.opened.lock().unwrap();
            assert_eq!(calls.len(), if started { 3 } else { 2 });
            if started {
                assert_eq!(calls[0], calls[2]);
            }
        }
    }

    #[test]
    fn encoder_failure_keeps_bitrate_but_decoder_rejection_removes_both_rate_controls() {
        for preferred in [false, true] {
            for decoder in [false, true] {
                let screens = Engines { no_software: true, ..Default::default() };
                let mut r = request(StreamProfile::Smooth);
                r.codecs = vec![VideoCodec::H264];
                if preferred {
                    r.tuning.as_mut().unwrap().preferred = Some(VideoCodec::H264);
                }
                let mut policy = Policy::new(&r, Some(60));
                let mut enc = policy.open(&screens, 1920, 1080).unwrap();
                if !preferred {
                    assert!(!policy.retry(enc.format(), Fallback::Throughput));
                }
                if decoder {
                    if policy.retry(enc.format(), Fallback::Decoder) {
                        enc = policy.open(&screens, 1920, 1080).unwrap();
                        assert!(enc.format().full_chroma);
                    }
                    assert!(screens.opened.lock().unwrap().iter().all(|(v, _, _)| *v != VideoOptions::default()));
                } else {
                    assert!(policy.encoder_failed(&*enc));
                    enc = policy.open(&screens, 1920, 1080).unwrap();
                    assert_eq!(enc.format(), VideoFormat::default());
                    let calls = screens.opened.lock().unwrap();
                    assert_eq!(calls[1], (calls[0].0, Acceleration::Disabled, 60));
                    assert_eq!(calls[2], (VideoOptions::default(), Acceleration::Auto, 60));
                    assert_eq!(calls.len(), 3);
                }
            }
        }
    }

    #[test]
    fn the_nominal_downgrade_retries_only_eligible_ranked_options_once() {
        use Acceleration::{Auto, Disabled};
        for ceiling in [60, 30] {
            let mut screens = Engines { no_software: true, ..Default::default() };
            let mut r = request(StreamProfile::Smooth);
            r.codecs = vec![VideoCodec::H264];
            let mut policy = Policy::new(&r, Some(120));
            let hw = policy.open(&screens, 1920, 1080).unwrap();
            let quality = policy.opened.unwrap();
            assert_ne!(quality, VideoOptions::default());
            assert!(!policy.retry(hw.format(), Fallback::Throughput));
            assert!(policy.encoder_failed(&*hw));
            screens.auto_ceiling = Some(ceiling);
            let next = policy.open(&screens, 1920, 1080);
            assert_eq!((policy.fps, policy.limit), (60, Some(StreamLimit::Engine)));
            assert!(!policy.compare_simple);
            if ceiling == 60 {
                let mut enc = next.unwrap();
                assert_eq!(policy.opened, Some(VideoOptions::default()));
                let now = Instant::now();
                for _ in 0..WINDOW {
                    policy.completed(enc.engine(), Duration::from_millis(25), now);
                }
                assert!(!policy.try_software(&screens, &mut enc, r.most, None, now));
            } else {
                assert!(next.is_err());
            }
            assert_eq!(
                *screens.opened.lock().unwrap(),
                [
                    (quality, Auto, 120),
                    (quality, Disabled, 120),
                    (VideoOptions::default(), Auto, 120),
                    (VideoOptions::default(), Auto, 60),
                ]
            );
        }
    }

    fn rank_pair(screens: &Engines, hz: u32, codecs: [VideoCodec; 2]) -> (Policy, VideoOptions, VideoOptions) {
        let mut r = request(StreamProfile::Smooth);
        r.codecs = codecs.to_vec();
        let mut policy = Policy::new(&r, Some(hz));
        let mut rx = Feedback::default();
        for (codec, ms) in codecs.into_iter().zip([18, 27]) {
            let enc = policy.open(screens, 1920, 1080).unwrap();
            let format = enc.format();
            assert_eq!(format.codec, codec);
            let peer = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
            let reason = (0..8).find_map(|_| {
                rx.ack(Duration::from_millis(2), Some(peer));
                policy.observe(format, enc.engine(), Duration::from_millis(ms), &rx)
            });
            assert!(policy.retry(format, reason.unwrap()));
        }
        let calls = screens.opened.lock().unwrap();
        (policy, calls[0].0, calls[1].0)
    }

    #[test]
    fn the_best_measured_path_gets_the_first_lower_rate_open_unless_rejected_by_the_decoder() {
        for (ceiling, reject_first) in [(60, false), (30, false), (60, true)] {
            let mut screens = Engines::default();
            let (mut policy, h264, hevc) = rank_pair(&screens, 120, [VideoCodec::H264, VideoCodec::Hevc]);
            if reject_first {
                let winner = policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(winner.format(), h264.format);
                assert!(policy.retry(winner.format(), Fallback::Decoder));
                screens.auto_ceiling = Some(ceiling);
                let next = policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(next.format(), hevc.format);
                assert_eq!(
                    &screens.opened.lock().unwrap()[3..],
                    &[(hevc, Acceleration::Auto, 120), (hevc, Acceleration::Auto, 60)]
                );
                continue;
            }
            screens.auto_ceiling = Some(ceiling);
            let best = policy.open(&screens, 1920, 1080);
            assert_eq!(policy.fps, 60);
            assert_eq!(policy.retries, policy.retry_limit());
            assert!(!policy.compare_simple);
            let bitrate = VideoOptions::default();
            let mut expected = vec![(h264, 120), (hevc, 120), (h264, 120), (hevc, 120), (bitrate, 120), (h264, 60)];
            if ceiling == 60 {
                let enc = best.unwrap();
                assert_eq!(enc.format(), h264.format);
                assert!(policy.retry(enc.format(), Fallback::Decoder));
                let next = policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(next.format(), hevc.format);
                assert!(!policy.retry(next.format(), Fallback::Decoder));
                expected.push((hevc, 60));
            } else {
                assert!(best.is_err());
                expected.extend([(hevc, 60), (bitrate, 60)]);
            }
            let calls = screens.opened.lock().unwrap();
            assert_eq!(*calls, expected.into_iter().map(|(v, hz)| (v, Acceleration::Auto, hz)).collect::<Vec<_>>());
        }
    }

    #[test]
    fn the_lower_rate_winner_survives_an_intermediate_open() {
        use Acceleration::Auto;
        for hz in [60, 90, 120] {
            for why in [Fallback::Decoder, Fallback::Encoder] {
                let mut screens = Engines::default();
                let (mut policy, quality, hevc) = rank_pair(&screens, hz, [VideoCodec::H264, VideoCodec::Hevc]);
                screens.unavailable.push(VideoCodec::H264);
                let interim = policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(interim.format(), hevc.format);
                assert!(policy.retry(interim.format(), why));
                screens.unavailable.clear();
                screens.auto_ceiling = Some(if hz > 60 && why == Fallback::Decoder { 60 } else { 30 });
                let next = policy.open(&screens, 1920, 1080);
                let mut expected = vec![(quality, Auto, hz), (hevc, Auto, hz), (VideoOptions::default(), Auto, hz)];
                if hz > 60 {
                    assert_eq!((policy.fps, policy.limit), (60, Some(StreamLimit::Engine)));
                    expected.push((quality, Auto, 60));
                    if why == Fallback::Decoder {
                        assert_eq!(next.unwrap().format(), quality.format);
                        assert!(!policy.retry(quality.format, Fallback::Decoder));
                    } else {
                        assert!(next.is_err());
                        expected.push((VideoOptions::default(), Auto, 60));
                    }
                } else {
                    assert!(next.is_err());
                    assert_eq!(policy.limit, Some(StreamLimit::Refresh));
                }
                assert_eq!(&screens.opened.lock().unwrap()[2..], expected);
                assert!(!policy.compare_simple);
                assert_eq!(policy.retries, policy.retry_limit());
            }
        }
    }

    #[test]
    fn the_lower_rate_ranking_survives_an_intermediate_open_but_not_format_rejection() {
        use Acceleration::{Auto, Disabled};
        use VideoCodec::{H264, Hevc};
        for hz in [60, 90, 120] {
            for (codecs, why) in [
                ([H264, Hevc], Fallback::Decoder),
                ([Hevc, H264], Fallback::Decoder),
                ([H264, Hevc], Fallback::Encoder),
            ] {
                let mut screens = Engines { no_software: true, ..Default::default() };
                let (mut policy, first, second) = rank_pair(&screens, hz, codecs);
                let hevc = if first.format.codec == Hevc { first } else { second };
                screens.no_quality = true;
                let bitrate = VideoOptions::default();
                let interim = policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(policy.opened, Some(bitrate));
                screens.no_quality = false;
                let mut expected = vec![(first, Auto, hz), (second, Auto, hz), (bitrate, Auto, hz)];
                if why == Fallback::Decoder {
                    // Only HEVC can remain: both H.264 variants share the rejected wire format.
                    assert_eq!(policy.retry(interim.format(), why), hz > 60);
                } else {
                    assert!(policy.encoder_failed(&*interim));
                    expected.push((bitrate, Disabled, hz));
                    if hz == 60 {
                        assert!(policy.open(&screens, 1920, 1080).is_err());
                    }
                }
                if hz > 60 {
                    if why == Fallback::Encoder {
                        let winner = policy.open(&screens, 1920, 1080).unwrap();
                        expected.push((first, Auto, 60));
                        assert_eq!(winner.format(), first.format);
                        assert!(policy.retry(winner.format(), Fallback::Decoder));
                    }
                    let last = policy.open(&screens, 1920, 1080).unwrap();
                    expected.push((hevc, Auto, 60));
                    assert_eq!(last.format(), hevc.format);
                    assert!(!policy.encoder_failed(&*last));
                    assert_eq!((policy.fps, policy.limit), (60, Some(StreamLimit::Engine)));
                }
                assert_eq!(&screens.opened.lock().unwrap()[2..], expected);
            }
        }
    }

    #[test]
    fn an_unavailable_auto_after_promotion_can_still_open_bitrate() {
        let screens = Engines { fail_reopen: true, ..Default::default() };
        let mut r = request(StreamProfile::Smooth);
        r.codecs = vec![VideoCodec::H264];
        let mut policy = Policy::new(&r, Some(60));
        let mut enc = policy.open(&screens, 1920, 1080).unwrap();
        assert!(!policy.retry(enc.format(), Fallback::Throughput));
        let now = Instant::now();
        for _ in 0..WINDOW {
            policy.completed(enc.engine(), Duration::from_millis(24), now);
        }
        assert!(policy.try_software(&screens, &mut enc, r.most, None, now));
        policy.reset_samples();
        for _ in 0..WINDOW {
            policy.completed(enc.engine(), Duration::from_millis(8), now);
        }
        assert!(!policy.rollback_due(now));
        assert!(policy.encoder_failed(&*enc));
        enc = policy.open(&screens, 1920, 1080).unwrap();
        let calls = screens.opened.lock().unwrap();
        assert_eq!(calls[2], calls[0]);
        assert_eq!(calls[3], (VideoOptions::default(), Acceleration::Auto, 60));
        assert_eq!(enc.engine(), Engine::Hardware);
        assert_eq!(calls.len(), 4);
    }

    #[test]
    fn only_published_software_can_rescue_a_rollback_before_its_first_output() {
        for (sw_sent, hw_sent) in [(true, false), (true, true), (false, false)] {
            let screens = Engines::default();
            let mut r = request(StreamProfile::Smooth);
            r.codecs = vec![VideoCodec::H264];
            let mut policy = Policy::new(&r, Some(60));
            let mut enc = policy.open(&screens, 1920, 1080).unwrap();
            let now = Instant::now();
            for _ in 0..WINDOW {
                policy.completed(enc.engine(), Duration::from_millis(25), now);
            }
            assert!(policy.try_software(&screens, &mut enc, r.most, None, now));
            policy.reset_samples();
            if sw_sent {
                policy.published();
            }
            assert!(policy.rollback_due(now + Duration::from_secs(3)));
            assert!(policy.rollback(&screens, &mut enc, r.most));
            if hw_sent {
                policy.published();
            }
            assert!(policy.encoder_failed(&*enc));
            enc = policy.open(&screens, 1920, 1080).unwrap();
            let calls = screens.opened.lock().unwrap();
            if sw_sent && !hw_sent {
                assert_eq!(calls[3], calls[1]);
                assert_eq!(enc.engine(), Engine::Software);
                assert!(policy.testing.is_none() && policy.proven_software.is_none());
                drop(calls);
                assert!(policy.encoder_failed(&*enc));
                policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(screens.opened.lock().unwrap()[4].0, VideoOptions::default());
            } else {
                assert_eq!(calls[3], (VideoOptions::default(), Acceleration::Auto, 60));
            }
        }
    }

    #[test]
    fn bitrate_is_still_available_if_the_deferred_quality_encoder_cannot_reopen() {
        let screens = Engines { software_h264: true, fail_reopen: true, ..Default::default() };
        let mut r = request(StreamProfile::Smooth);
        r.codecs = vec![VideoCodec::H264];
        let mut policy = Policy::new(&r, Some(60));
        let enc = policy.open(&screens, 1920, 1080).unwrap();
        assert_eq!(enc.engine(), Engine::Software);
        let calls = screens.opened.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], calls[1]);
        assert_ne!(calls[0].0, VideoOptions::default());
        assert_eq!(calls[2].0, VideoOptions::default());
        assert_eq!(policy.opened, Some(calls[2].0));
    }

    #[test]
    fn an_unavailable_rollback_does_not_drop_a_working_software_stream() {
        for fail_reopen in [true, false] {
            let mut screens = Engines { fail_reopen, ..Default::default() };
            let r = request(StreamProfile::Smooth);
            let mut policy = Policy::new(&r, Some(60));
            let mut enc = policy.open(&screens, 1920, 1080).unwrap();
            let now = Instant::now();
            for _ in 0..WINDOW {
                policy.completed(enc.engine(), Duration::from_millis(22), now);
            }
            assert!(policy.try_software(&screens, &mut enc, r.most, None, now));
            policy.reset_samples();
            screens.software_h264 = true;
            let original = std::ptr::from_ref(&*enc);
            assert!(policy.rollback_due(now + Duration::from_secs(2)));
            assert!(!policy.rollback(&screens, &mut enc, r.most));
            assert!(std::ptr::eq(original, &*enc));
            assert!(!policy.rollback_due(now + Duration::from_secs(3)));
            assert!(policy.proven_software.is_none());
            assert_eq!(screens.opened.lock().unwrap().len(), 3);
        }
    }

    #[test]
    fn a_failed_backend_is_not_retried_or_applied_to_the_next_codec() {
        for outcome in ["disabled unavailable", "disabled fails", "rejected trial", "auto unavailable"] {
            let screens = Engines {
                no_software: outcome == "disabled unavailable",
                fail_reopen: outcome == "auto unavailable",
                ..Default::default()
            };
            let r = request(StreamProfile::Smooth);
            let mut policy = Policy::new(&r, Some(60));
            let mut enc = policy.open(&screens, 1920, 1080).unwrap();
            if matches!(outcome, "rejected trial" | "auto unavailable") {
                let now = Instant::now();
                for _ in 0..WINDOW {
                    policy.completed(enc.engine(), Duration::from_millis(25), now);
                }
                assert!(policy.try_software(&screens, &mut enc, r.most, None, now));
                if outcome == "rejected trial" {
                    assert!(policy.encoder_failed(&*enc));
                    enc = policy.open(&screens, 1920, 1080).unwrap();
                    assert_eq!(enc.engine(), Engine::Hardware);
                }
            }
            assert!(policy.encoder_failed(&*enc));
            enc = policy.open(&screens, 1920, 1080).unwrap();
            if outcome == "disabled fails" {
                assert_eq!(enc.engine(), Engine::Software);
                assert!(policy.encoder_failed(&*enc));
                enc = policy.open(&screens, 1920, 1080).unwrap();
            }
            assert_eq!((enc.format().codec, enc.engine()), (VideoCodec::Hevc, Engine::Hardware), "{outcome}");
            assert_eq!(policy.tuning, r.tuning.unwrap());
            let calls = screens.opened.lock().unwrap();
            assert_eq!(calls.iter().filter(|(_, a, _)| *a == Acceleration::Disabled).count(), 1);
            assert_eq!(calls[0].0, calls[1].0);
            assert_eq!(calls.last().unwrap().1, Acceleration::Auto);
        }
    }

    #[test]
    fn an_auto_software_winner_can_reopen_when_the_other_codec_is_unavailable() {
        let screens = Engines { software_h264: true, unavailable: vec![VideoCodec::Hevc], ..Default::default() };
        let r = request(StreamProfile::Smooth);
        let mut policy = Policy::new(&r, Some(60));
        let enc = policy.open(&screens, 1920, 1080).unwrap();
        let quality = policy.opened.unwrap();
        assert_eq!(enc.engine(), Engine::Software);
        let mut rx = Feedback::default();
        let cost = Duration::from_millis(6);
        let peer = FrameFeedback { format: enc.format(), decoder: Engine::Hardware, ..Default::default() };
        let reason = (0..8).find_map(|_| {
            policy.completed(enc.engine(), cost, Instant::now());
            rx.ack(cost, Some(peer));
            policy.observe(enc.format(), enc.engine(), cost, &rx)
        });
        assert!(policy.retry(enc.format(), reason.unwrap()));
        let winner = policy.open(&screens, 1920, 1080).unwrap();
        assert_eq!(winner.engine(), Engine::Software);
        assert_eq!(policy.opened, Some(quality));
        assert_ne!(quality, VideoOptions::default());
    }

    #[test]
    fn the_best_slow_hardware_competes_with_h264_software_after_the_format_ranking() {
        use VideoCodec::{Av1, H264, Hevc};
        for (sw, prepare, decode, winner, unavailable) in [
            (7, 2, 4, H264, vec![]),
            (7, 2, 4, H264, vec![Hevc]),
            (7, 2, 4, H264, vec![Hevc, Av1]),
            (7, 20, 4, Hevc, vec![]),
            (7, 2, 28, Hevc, vec![]),
            (24, 0, 4, Hevc, vec![]),
        ] {
            let mut screens = Engines::default();
            let mut r = request(StreamProfile::Smooth);
            r.codecs.push(Av1);
            let mut policy = Policy::new(&r, Some(60));
            let mut enc = policy.open(&screens, 1920, 1080).unwrap();
            let mut credits = Credits::default();
            let ms = Duration::from_millis(1);
            for _ in 0..50 {
                let format = enc.format();
                let (work, prep, rx) = match (format.codec, enc.engine()) {
                    (VideoCodec::H264, Engine::Software) => (sw, prepare, decode),
                    (VideoCodec::H264, _) => (30, 0, 3),
                    (VideoCodec::Av1, _) => (28, 0, 3),
                    _ => (25, 0, 3),
                };
                let input = Submission {
                    motion: true,
                    cost: (work + prep) * ms,
                    local: work * ms,
                    prepare: prep * ms,
                    ..Default::default()
                };
                policy.published();
                credits.sent(Instant::now(), input, Some(enc.engine()));
                credits.ack(rx * ms, Some(FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() }));
                if let Some(why) = credits.observe(&mut policy, format)
                    && policy.retry(format, why)
                {
                    enc = policy.open(&screens, 1920, 1080).unwrap();
                }
                let now = Instant::now();
                if policy.rollback_due(now) {
                    assert!(policy.rollback(&screens, &mut enc, r.most));
                    policy.reset_samples();
                    break;
                } else if policy.try_software(&screens, &mut enc, r.most, None, now) {
                    policy.reset_samples();
                }
            }
            assert_eq!(enc.format().codec, winner);
            assert_eq!(policy.retries, policy.retry_limit());
            let calls = screens.opened.lock().unwrap().clone();
            assert_eq!(calls[1].0.format.codec, Hevc);
            assert_eq!(calls[2].0.format.codec, Av1);
            assert_eq!(calls[3], calls[1]);
            assert_eq!(calls[4], (calls[0].0, Acceleration::Disabled, 60));
            if winner == Hevc {
                assert_eq!(calls[5], calls[1]);
                assert_eq!(calls.len(), 6);
                // The restored HEVC encoder failed before producing output.
                assert!(policy.encoder_failed(&*enc));
                enc = policy.open(&screens, 1920, 1080).unwrap();
                assert_eq!(enc.engine(), Engine::Software);
                assert_eq!(screens.opened.lock().unwrap()[6], calls[4]);
            } else {
                assert_eq!(calls.len(), 5);
                assert_eq!(enc.engine(), Engine::Software);
                assert!(policy.proven_software.is_some());
                screens.unavailable = unavailable;
                assert!(policy.encoder_failed(&*enc));
                enc = policy.open(&screens, 1920, 1080).unwrap();
                let expected = [Hevc, Av1, H264][screens.unavailable.len()];
                assert_eq!((enc.format().codec, enc.engine()), (expected, Engine::Hardware));
                let recovered = screens.opened.lock().unwrap();
                assert_eq!(&recovered[5..], &[calls[1], calls[2], calls[0]][..=screens.unavailable.len()]);
                drop(recovered);
                assert!(!policy.try_software(&screens, &mut enc, r.most, None, Instant::now()));
                if expected == Hevc {
                    // If Auto later returns the failed Quality SW backend,
                    // skip it rather than cycling back through that chain.
                    screens.software_h264 = true;
                    screens.unavailable.push(Av1);
                    assert!(policy.encoder_failed(&*enc));
                    enc = policy.open(&screens, 1920, 1080).unwrap();
                    assert_eq!(policy.opened, Some(VideoOptions::default()));
                    assert!(!policy.encoder_failed(&*enc));
                    assert_eq!(screens.opened.lock().unwrap().len(), 9);
                }
            }
        }
    }

    #[test]
    fn a_spike_nonlocal_pressure_and_missing_120hz_are_not_reasons_to_switch_backend() {
        let screens = Engines::default();
        let mut r = request(StreamProfile::Gaming);
        r.tuning.as_mut().unwrap().preferred = Some(VideoCodec::H264);
        let mut policy = Policy::new(&r, Some(120));
        let mut enc = policy.open(&screens, 1920, 1080).unwrap();
        let now = Instant::now();
        let mut rx = Feedback::default();
        let peer = FrameFeedback { format: enc.format(), decoder: Engine::Hardware, ..Default::default() };
        for (ms, decode, hz) in [(6, 3, 120), (10, 3, 90), (15, 3, 60), (3, 45, 60)] {
            policy.reset_samples();
            for _ in 0..WINDOW {
                let cost = Duration::from_millis(ms);
                policy.completed(enc.engine(), cost, now);
                rx.ack(Duration::from_millis(decode), Some(peer));
                assert_eq!(policy.observe(enc.format(), enc.engine(), cost, &rx), None);
            }
            assert_eq!(policy.effective(), hz);
            policy.completed(enc.engine(), Duration::from_millis(350), now);
            assert!(!policy.try_software(&screens, &mut enc, r.most, Some(StreamLimit::Encoder), now));
        }
        for why in [StreamLimit::Network, StreamLimit::Display, StreamLimit::Decoder, StreamLimit::Hidden] {
            for _ in 0..WINDOW {
                policy.completed(enc.engine(), Duration::from_millis(30), now);
            }
            assert!(!policy.try_software(&screens, &mut enc, r.most, Some(why), now));
        }
        assert_eq!(screens.opened.lock().unwrap().len(), 1);
    }

    #[test]
    fn intermittent_overload_can_prove_software_and_win_the_codec_comparison() {
        let screens = Engines::default();
        let r = request(StreamProfile::Smooth);
        let mut policy = Policy::new(&r, Some(60));
        let mut enc = policy.open(&screens, 1920, 1080).unwrap();
        let now = Instant::now();
        let mut rx = Feedback::default();
        let mut sample = |p: &mut Policy, e: &dyn Encoder, ms| {
            let cost = Duration::from_millis(ms);
            let format = e.format();
            p.completed(e.engine(), cost, now);
            rx.ack(
                Duration::from_millis(2),
                Some(FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() }),
            );
            p.observe(format, e.engine(), cost, &rx)
        };
        // Never eight consecutive misses, but well above the 60 Hz budget.
        for i in 0..WINDOW {
            assert_eq!(sample(&mut policy, &*enc, if i % 2 == 0 { 30 } else { 10 }), None);
        }
        assert!(policy.try_software(&screens, &mut enc, r.most, None, now));
        policy.reset_samples();
        for _ in 0..WINDOW {
            assert_eq!(sample(&mut policy, &*enc, 9), None);
            assert!(!policy.rollback_due(now));
        }
        for (codec, cost) in [(VideoCodec::H264, 9), (VideoCodec::Hevc, 25)] {
            assert_eq!(enc.format().codec, codec);
            let reason = (0..8).find_map(|_| sample(&mut policy, &*enc, cost)).unwrap();
            assert!(policy.retry(enc.format(), reason));
            enc = policy.open(&screens, 1920, 1080).unwrap();
        }
        assert_eq!((enc.format(), enc.engine()), (VideoFormat::default(), Engine::Software));
        let calls = screens.opened.lock().unwrap();
        assert_eq!(calls[1], calls[3]);
        assert_eq!(calls[2].1, Acceleration::Auto);
        let original = calls[0];
        drop(calls);
        assert!(policy.encoder_failed(&*enc));
        enc = policy.open(&screens, 1920, 1080).unwrap();
        assert_eq!(enc.engine(), Engine::Hardware);
        assert_eq!(screens.opened.lock().unwrap().last(), Some(&original));
        assert!(policy.encoder_failed(&*enc));
        enc = policy.open(&screens, 1920, 1080).unwrap();
        assert_eq!(enc.format().codec, VideoCodec::Hevc);
        assert_eq!(screens.opened.lock().unwrap().len(), 6);
    }

    #[test]
    fn a_pause_or_nonlocal_limit_discards_even_a_partial_window() {
        let screens = Engines::default();
        let r = request(StreamProfile::Smooth);
        let mut policy = Policy::new(&r, Some(60));
        let mut enc = policy.open(&screens, 1920, 1080).unwrap();
        let start = Instant::now();
        let later = start + Duration::from_secs(1);
        let slow = Duration::from_millis(30);
        for _ in 1..WINDOW {
            policy.completed(enc.engine(), slow, start);
        }
        policy.completed(enc.engine(), slow, later);
        assert!(!policy.try_software(&screens, &mut enc, r.most, None, later));
        assert!(!policy.try_software(&screens, &mut enc, r.most, Some(StreamLimit::Network), later));
        for _ in 1..WINDOW {
            policy.completed(enc.engine(), slow, later);
        }
        assert!(!policy.try_software(&screens, &mut enc, r.most, None, later));
        policy.completed(enc.engine(), slow, later);
        assert!(!policy.try_software(&screens, &mut enc, r.most, None, later + Duration::from_secs(1)));
        assert_eq!(screens.opened.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_alternate_hardware_codec_gets_its_high_rate_before_a_software_trial() {
        let screens = Engines::default();
        let r = request(StreamProfile::Gaming);
        let mut policy = Policy::new(&r, Some(120));
        let mut enc = policy.open(&screens, 1920, 1080).unwrap();
        let mut rx = Feedback::default();
        for _ in 0..24 {
            let format = enc.format();
            let cost = Duration::from_millis(if format.codec == VideoCodec::H264 { 25 } else { 6 });
            policy.completed(enc.engine(), cost, Instant::now());
            rx.ack(
                Duration::from_millis(2),
                Some(FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() }),
            );
            if let Some(why) = policy.observe(format, enc.engine(), cost, &rx) {
                assert!(policy.retry(format, why));
                enc = policy.open(&screens, 1920, 1080).unwrap();
            }
            assert!(!policy.try_software(&screens, &mut enc, r.most, None, Instant::now()));
        }
        assert_eq!((enc.format().codec, policy.effective()), (VideoCodec::Hevc, 120));
        assert_eq!(screens.opened.lock().unwrap().len(), 2);
    }

    #[test]
    fn an_existing_software_choice_and_manual_settings_do_not_start_another_trial() {
        for mode in ["auto software", "disabled", "full", "lossless", "other codec"] {
            let screens = Engines { software_h264: mode == "auto software", ..Default::default() };
            let mut r = request(StreamProfile::Smooth);
            let tuning = r.tuning.as_mut().unwrap();
            match mode {
                "auto software" => r.codecs = vec![VideoCodec::H264],
                "disabled" => tuning.acceleration = Acceleration::Disabled,
                "full" => tuning.chroma = Chroma::Full,
                "lossless" => r.quality = StreamQuality::Lossless,
                _ => tuning.preferred = Some(VideoCodec::Hevc),
            }
            let mut policy = Policy::new(&r, Some(60));
            let mut enc = policy.open(&screens, 1920, 1080).unwrap();
            let opened = screens.opened.lock().unwrap().len();
            let now = Instant::now();
            for _ in 0..WINDOW {
                policy.completed(enc.engine(), Duration::from_millis(24), now);
            }
            assert!(!policy.try_software(&screens, &mut enc, r.most, None, now));
            let calls = screens.opened.lock().unwrap();
            assert_eq!(calls.len(), opened);
            if mode == "auto software" {
                assert_eq!(enc.engine(), Engine::Software);
                assert!(calls.iter().all(|(v, a, _)| *v != VideoOptions::default() && *a == Acceleration::Auto));
            }
        }
    }

    #[test]
    fn exclusive_wait_can_exceed_the_floor_but_unmeasured_readback_cannot_prove_a_gain() {
        let screens = Engines::default();
        let r = request(StreamProfile::Smooth);
        let mut policy = Policy::new(&r, Some(60));
        let mut enc = policy.open(&screens, 1920, 1080).unwrap();
        let now = Instant::now();
        let ms = Duration::from_millis(1);
        // The 9 ms collector returned before the slot expired. Only the
        // wait after the next slot was due belongs to this submission.
        let exclusive = 25 * ms - Duration::from_secs(1) / 60;
        for _ in 0..WINDOW {
            policy.completed(enc.engine(), 9 * ms + exclusive, now);
        }
        assert!(policy.try_software(&screens, &mut enc, r.most, None, now));
        policy.reset_samples();
        for i in 0..WINDOW {
            let input = Submission { motion: true, local: 2 * ms, unmeasured_readback: i == 0, ..Default::default() };
            policy.record(enc.engine(), input, ms, now);
        }
        assert!(!policy.rollback_due(now));
        assert!(policy.rollback_due(now + Duration::from_secs(2)));
    }

    #[test]
    fn buffered_inputs_charge_one_call_per_output_without_charging_the_gap_or_the_next_input() {
        use super::super::{References, Submission};

        let screens = Engines::default();
        let mut r = request(StreamProfile::Smooth);
        r.tuning.as_mut().unwrap().preferred = Some(VideoCodec::H264);
        let mut policy = Policy::new(&r, Some(60));
        let mut enc = policy.open(&screens, 1920, 1080).unwrap();
        let mut refs = References::default();
        let mut credits = Credits::default();
        let format = enc.format();
        let ms = Duration::from_millis(1);
        for _ in 0..WINDOW {
            let input = Submission { motion: true, cost: 40 * ms, local: 10 * ms, ..Default::default() };
            refs.submitted(input, false, true, None);
            refs.submitted(input, false, false, None);
            for _ in 0..2 {
                credits.sent(Instant::now(), refs.inputs.pop_front().unwrap(), Some(enc.engine()));
                credits.ack(ms, Some(FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() }));
            }
            assert_eq!(credits.observe(&mut policy, format), None);
        }
        assert_eq!(LocalCosts::mean(policy.local.samples), 10 * ms);
        assert!(!policy.try_software(&screens, &mut enc, r.most, Some(StreamLimit::Encoder), Instant::now()));
    }

    #[test]
    fn a_software_decoder_can_disqualify_an_accelerated_encoder() {
        let mut policy = Policy::new(&request(StreamProfile::Gaming), Some(120));
        let mut rx = Feedback::default();
        let mut format = VideoFormat::default();
        for i in 0..20 {
            let decoder = if i < 8 { Engine::Software } else { Engine::Hardware };
            rx.ack(Duration::from_millis(5), Some(FrameFeedback { format, decoder, ..Default::default() }));
            if let Some(reason) = policy.observe(format, Engine::Hardware, Duration::from_millis(3), &rx) {
                assert_eq!(i, 7);
                assert!(policy.retry(format, reason));
                format = policy.open(&Engines::default(), 1920, 1080).unwrap().format();
            }
        }
        assert_eq!(format.codec, VideoCodec::Hevc);
        assert_eq!(policy.effective(), 120);
    }

    #[test]
    fn all_slow_paths_return_to_the_fastest_without_flapping() {
        let mut r = request(StreamProfile::Smooth);
        r.codecs.push(VideoCodec::Av1);
        let mut policy = Policy::new(&r, Some(120));
        let mut rx = Feedback::default();
        let mut trials = Vec::new();
        for _ in 0..4 {
            let format = policy.open(&Engines::default(), 1920, 1080).unwrap().format();
            trials.push(format.codec);
            let (decoder, cost) = match format.codec {
                VideoCodec::H264 => (Engine::Software, 5),
                VideoCodec::Hevc => (Engine::Hardware, 10),
                _ => (Engine::Hardware, 16),
            };
            for _ in 0..24 {
                let feedback = FrameFeedback { format, decoder, ..Default::default() };
                rx.ack(Duration::from_millis(cost), Some(feedback));
                if let Some(reason) = policy.observe(format, Engine::Hardware, Duration::from_millis(3), &rx) {
                    assert!(trials.len() < 4 && policy.retry(format, reason));
                    break;
                }
            }
        }
        assert_eq!(trials, [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::Hevc]);
        assert_eq!(policy.effective(), 90);
    }

    #[test]
    fn automatic_compares_simple_codecs_after_full_chroma_and_breaks_rate_ties_by_cost() {
        let mut request = request(StreamProfile::Automatic);
        request.codecs.push(VideoCodec::Av1);
        request.tuning.as_mut().unwrap().fps = FrameRate::Fps120;
        let mut policy = Policy::new(&request, Some(120));
        let full = policy.options[0].format;
        assert!(full.full_chroma);
        let mut rx = Feedback::default();
        for (format, decoder, ms) in [
            (full, Engine::Mixed, 4),
            (VideoFormat::default(), Engine::Software, 7),
            (VideoFormat { codec: VideoCodec::Hevc, full_chroma: false }, Engine::Software, 5),
            (VideoFormat { codec: VideoCodec::Av1, full_chroma: false }, Engine::Hardware, 14),
        ] {
            if !format.full_chroma {
                assert_eq!(policy.open(&Engines::default(), 1920, 1080).unwrap().format(), format);
            }
            let reason = (0..8).find_map(|_| {
                rx.ack(Duration::from_millis(ms), Some(FrameFeedback { format, decoder, ..Default::default() }));
                policy.observe(format, Engine::Hardware, Duration::from_millis(3), &rx)
            });
            assert!(policy.retry(format, reason.unwrap()));
        }
        let best = policy.open(&Engines::default(), 1920, 1080).unwrap().format();
        assert_eq!(best, VideoFormat { codec: VideoCodec::Hevc, full_chroma: false });
        assert!(!policy.retry(best, Fallback::Throughput));
    }

    #[test]
    fn a_pause_breaks_slow_runs_even_when_both_bursts_are_observed_together() {
        let mut policy = Policy::new(&request(StreamProfile::Gaming), Some(180));
        let mut credits = Credits::default();
        let format = VideoFormat::default();
        policy.opened = policy.options.iter().find(|v| v.format == format).copied();
        let peer = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
        let ms = Duration::from_millis(1);
        let motion = Submission { motion: true, cost: ms, local: ms, ..Default::default() };
        let mut sent = Instant::now();
        for i in 0..19 {
            let decode = if i < 12 { ms } else { 9 * ms };
            credits.sent(sent, motion, Some(Engine::Hardware));
            credits.ack_at(sent + decode, decode, Some(peer));
            sent += 15 * ms;
            if i != 18 {
                assert_eq!(credits.observe(&mut policy, format), None);
            }
        }
        assert_eq!(policy.effective(), 120);
        for _ in 0..3 {
            sent += 100 * ms;
            credits.sent(sent, Submission::default(), Some(Engine::Hardware));
            credits.ack_at(sent + ms, ms, None);
        }
        sent += 300 * ms; // >500 ms since motion, <500 ms since the final refinement
        for i in 1..=8 {
            credits.sent(sent, motion, Some(Engine::Hardware));
            credits.ack_at(sent + 9 * ms, 9 * ms, None);
            sent += 15 * ms;
            if i < 8 {
                assert_eq!(credits.observe(&mut policy, format), None);
                assert_eq!(policy.effective(), 120);
                // The encoder's own costs wait for its clocks to wake.
                assert_eq!(policy.local.count, 0);
            }
        }
        assert_eq!(credits.observe(&mut policy, format), Some(Fallback::Throughput));
        assert_eq!(policy.effective(), 90);
        assert_eq!(policy.trial.cost, 8 * 9 * ms);
    }

    #[test]
    fn long_processing_is_not_idle_and_a_rejected_decoder_survives_a_pause() {
        let format = VideoFormat::default();
        let peer = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
        let ms = Duration::from_millis(1);
        for (encode, decode) in [(600 * ms, ms), (ms, 600 * ms)] {
            let mut credits = Credits::default();
            let mut policy = Policy::new(&request(StreamProfile::Gaming), Some(120));
            let mut now = Instant::now();
            for i in 1..=8 {
                now += encode;
                let motion = Submission { motion: true, cost: encode, ..Default::default() };
                credits.sent(now, motion, Some(Engine::Hardware));
                now += decode;
                credits.ack_at(now, decode, Some(peer));
                assert_eq!(credits.observe(&mut policy, format), (i == 8).then_some(Fallback::Throughput));
            }
            now += 2 * STREAM_PAUSE;
            credits.sent(now, Submission::default(), Some(Engine::Hardware));
            credits.ack_at(now + ms, ms, Some(FrameFeedback { failed: true, ..peer }));
            assert_eq!(credits.observe(&mut policy, format), Some(Fallback::Decoder));
        }
    }

    #[test]
    fn encoder_costs_while_clocks_wake_after_a_pause_are_no_evidence() {
        let ms = Duration::from_millis(1);
        let waking = 250 * ms;
        let mut costs = LocalCosts::default();
        let mut now = Instant::now();
        costs.record_after(waking, now, 5 * ms, 5 * ms);
        now += STREAM_PAUSE * 2;
        let start = now;
        // Cold pictures as motion starts again, then warm ones.
        while now < start + waking {
            costs.record_after(waking, now, 40 * ms, 40 * ms);
            now += 8 * ms;
        }
        assert_eq!(costs.count, 0);
        for _ in 0..WINDOW {
            costs.record_after(waking, now, 5 * ms, 5 * ms);
            now += 8 * ms;
        }
        assert_eq!(costs.count, WINDOW);
        assert_eq!(LocalCosts::mean(costs.samples), 5 * ms);
        // A pause starts it over.
        now += STREAM_PAUSE * 2;
        costs.record_after(waking, now, 40 * ms, 40 * ms);
        assert_eq!(costs.count, 0);
    }

    #[test]
    fn still_pictures_in_hardware_start_motion_at_the_fastest_rate_until_motion_says_otherwise() {
        let format = VideoFormat::default();
        let peer = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
        let ms = Duration::from_millis(1);
        let mut credits = Credits::default();
        let mut policy = Policy::new(&request(StreamProfile::Gaming), Some(120));
        let still = |credits: &mut Credits, policy: &mut Policy, engine| {
            for _ in 0..PROMOTE {
                credits.sent(Instant::now(), Submission { cost: 3 * ms, ..Default::default() }, Some(engine));
                credits.ack(2 * ms, Some(peer));
                assert_eq!(credits.observe(policy, format), None);
            }
        };
        still(&mut credits, &mut policy, Engine::Software);
        assert_eq!(policy.effective(), 60, "software proves nothing");
        still(&mut credits, &mut policy, Engine::Hardware);
        assert_eq!(policy.effective(), 120);
        // Motion that can't keep up lowers it, and stills don't undo that.
        for _ in 0..8 {
            let motion = Submission { motion: true, cost: 12 * ms, ..Default::default() };
            credits.sent(Instant::now(), motion, Some(Engine::Hardware));
            credits.ack(2 * ms, Some(peer));
            credits.observe(&mut policy, format);
        }
        assert!(policy.effective() < 120);
        let lowered = policy.effective();
        still(&mut credits, &mut policy, Engine::Hardware);
        assert_eq!(policy.effective(), lowered);
        // Motion that never got faster counts as much as being lowered.
        let mut policy = Policy::new(&request(StreamProfile::Gaming), Some(120));
        for _ in 0..MISS {
            let motion = Submission { motion: true, cost: 12 * ms, ..Default::default() };
            credits.sent(Instant::now(), motion, Some(Engine::Hardware));
            credits.ack(2 * ms, Some(peer));
            credits.observe(&mut policy, format);
        }
        still(&mut credits, &mut policy, Engine::Hardware);
        assert_eq!(policy.effective(), 60);
    }

    #[test]
    fn scroll_still_and_prior_generation_credits_do_not_train_the_codec() {
        let mut credits = Credits::default();
        let mut policy = Policy::new(&request(StreamProfile::Gaming), Some(120));
        let format = VideoFormat::default();
        let peer = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
        let ms = Duration::from_millis(1);
        let motion = Submission { motion: true, cost: 4 * ms, local: 3 * ms, ..Default::default() };
        let mut refs = super::super::References::default();
        refs.submitted(motion, false, true, None);
        let pending = refs.inputs.pop_front().unwrap();
        assert_eq!(pending, motion);
        credits.sent(Instant::now(), motion, Some(Engine::Hardware));
        credits.restart();
        credits.sent(Instant::now(), pending, Some(Engine::Hardware));
        credits.sent(Instant::now(), motion, None);
        credits.ack(ms, Some(FrameFeedback { failed: true, ..peer }));
        credits.ack(3 * ms, Some(peer));
        credits.ack(99 * ms, None);
        for _ in 0..15 {
            credits.sent(Instant::now(), Default::default(), Some(Engine::Hardware));
            credits.ack(ms, None);
        }
        assert_eq!(credits.ready.len(), 1);
        assert_eq!(credits.ready[0].frame.cost, 4 * ms);
        assert_eq!(credits.ready[0].peer.decode, 3 * ms);
        assert!(!credits.can_scroll(), "a GPU decoder never advertised a CPU reference");
        assert_eq!(credits.observe(&mut policy, format), None);
        assert_eq!(policy.effective(), 60);
    }

    #[test]
    fn replacing_an_encoder_forgets_headroom_and_pressure_even_at_the_same_ceiling() {
        use super::super::{Flow, FromWatcher, Submission};
        use std::time::Instant;

        let from = FromWatcher::default();
        *from.flow() = Flow::new(Adaptive::Detail, 2, 60);
        let mut policy = Policy::new(&request(StreamProfile::Gaming), Some(120));
        let format = VideoFormat::default();
        let peer = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
        let ms = Duration::from_millis(1);
        let mut now = Instant::now();
        for cost in [3 * ms; 12].into_iter().chain([30 * ms; 7]) {
            from.sent(now, 1024, Submission { motion: true, cost, ..Default::default() }, Some(Engine::Hardware));
            now += 32 * ms;
            from.credits().ack(ms, Some(peer));
            from.flow().ack(now, ms, false);
            assert_eq!(from.credits().observe(&mut policy, format), None);
        }
        assert_eq!(policy.effective(), 120);
        assert_eq!(from.flow().limited_by(), Some(StreamLimit::Encoder));
        let slow = Submission { motion: true, cost: 30 * ms, ..Default::default() };
        from.sent(now, 1024, slow, Some(Engine::Hardware));
        from.new_generation(&mut policy);
        assert_eq!(policy.effective(), 60);
        assert_eq!(from.flow().limited_by(), None);
        assert_eq!(from.flow().in_flight(), 1);
        from.sent(now, 1024, slow, Some(Engine::Hardware));
        for failed in [true, false] {
            from.credits().ack(ms, Some(FrameFeedback { failed, ..peer }));
            from.flow().ack(now + ms, ms, failed);
            assert_eq!(from.credits().observe(&mut policy, format), None);
        }
        assert_eq!(from.flow().in_flight(), 0);
        assert_eq!(policy.slow, 1);
    }

    #[test]
    fn a_failed_codec_preserves_requested_full_chroma() {
        let mut r = request(StreamProfile::Gaming);
        let tuning = r.tuning.as_mut().unwrap();
        tuning.chroma = Chroma::Full;
        tuning.preferred = Some(VideoCodec::Hevc);
        let mut policy = Policy::new(&r, Some(120));
        let first = policy.options[0].format;
        assert_eq!(first, VideoFormat { codec: VideoCodec::Hevc, full_chroma: true });
        assert!(policy.retry(first, Fallback::Encoder));
        assert_eq!(policy.options[0].format, VideoFormat { codec: VideoCodec::H264, full_chroma: true });
    }

    #[test]
    fn high_refresh_requires_both_displays_and_measured_headroom_on_both_engines() {
        let mut r = request(StreamProfile::Gaming);
        assert_eq!(ceiling(&r, None).0, 60);
        assert_eq!(ceiling(&r, Some(75)).0, 75);
        assert_eq!(ceiling(&r, Some(144)).0, 120);
        r.tuning.as_mut().unwrap().fps = FrameRate::Fps90;
        let mut policy = Policy::new(&r, Some(144));
        assert!(!policy.options[0].format.full_chroma);
        let format = VideoFormat::default();
        let mut rx = Feedback::default();
        for (decoder, cost, expected) in
            [(Engine::Software, 3, 60), (Engine::Hardware, 15, 60), (Engine::Hardware, 4, 90)]
        {
            for _ in 0..12 {
                rx.ack(Duration::from_millis(cost), Some(FrameFeedback { decoder, format, ..Default::default() }));
                policy.observe(format, Engine::Hardware, Duration::from_millis(3), &rx);
            }
            assert_eq!(policy.effective(), expected);
        }
        r.tuning.as_mut().unwrap().refresh_hz = Some(50);
        assert_eq!(ceiling(&r, Some(144)).0, 50);
    }

    #[test]
    fn jitter_and_a_rare_outlier_do_not_keep_the_stream_at_sixty() {
        let mut policy = Policy::new(&request(StreamProfile::Gaming), Some(120));
        let format = VideoFormat::default();
        let peer = FrameFeedback { format, decoder: Engine::Hardware, ..Default::default() };
        let mut rx = Feedback::default();
        let mut sample = |policy: &mut Policy, us| {
            rx.ack(Duration::from_micros(us), Some(peer));
            policy.observe(format, Engine::Hardware, Duration::from_millis(3), &rx)
        };
        // 9 ms is within Flow's allowance for a 8.3 ms budget.
        for _ in 0..PROMOTE - 2 {
            assert_eq!(sample(&mut policy, 9_000), None);
        }
        // One stall takes back a few, not the whole count.
        assert_eq!(sample(&mut policy, 20_000), None);
        for _ in 0..=MISS {
            assert_eq!(sample(&mut policy, 4_000), None);
        }
        assert_eq!(policy.effective(), 60);
        assert_eq!(sample(&mut policy, 4_000), None);
        assert_eq!(policy.effective(), 120);
    }

    #[test]
    fn slow_decode_can_trigger_a_single_stream_but_a_lone_spike_cannot() {
        let mut policy = Policy::new(&request(StreamProfile::Automatic), Some(60));
        let format = policy.options[0].format;
        let mut rx = Feedback::default();
        let mut sample = |policy: &mut Policy, ms| {
            let info = FrameFeedback { format, decoder: Engine::Software, ..Default::default() };
            rx.ack(Duration::from_millis(ms), Some(info));
            policy.observe(format, Engine::Hardware, Duration::from_millis(4), &rx)
        };
        assert_eq!(sample(&mut policy, 90), None);
        assert_eq!(sample(&mut policy, 4), None);
        for _ in 0..7 {
            assert_eq!(sample(&mut policy, 24), None);
        }
        assert_eq!(sample(&mut policy, 24), Some(Fallback::Throughput));
        assert!(policy.retry(format, Fallback::Throughput));
        assert_eq!(policy.options[0].format, VideoFormat::default());
        assert!(policy.options.iter().all(|v| v.format != format));
    }

    #[test]
    fn a_failed_preferred_codec_cannot_be_selected_again() {
        let mut r = request(StreamProfile::Smooth);
        r.tuning.as_mut().unwrap().preferred = Some(VideoCodec::Hevc);
        let mut policy = Policy::new(&r, Some(60));
        let format = policy.options[0].format;
        assert_eq!(format, VideoFormat { codec: VideoCodec::Hevc, full_chroma: false });
        assert!(policy.retry(format, Fallback::Decoder));
        assert_eq!(policy.options[0].format, VideoFormat::default());
        while policy.retry(policy.options[0].format, Fallback::Encoder) {}
        assert!(!policy.retry(policy.options[0].format, Fallback::Encoder));
        assert!(policy.retries <= 3);
    }
}
