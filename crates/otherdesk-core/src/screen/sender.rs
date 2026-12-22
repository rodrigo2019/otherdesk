//! Sends the pictures of a stream: captured, encoded and paced for the
//! watcher that answers them.

use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Submission {
    pub(super) key: bool,
    pub(super) motion: bool,
    pub(super) cost: Duration,
    /// Encoder work and waits that exclusively block the next input.
    pub(super) local: Duration,
    /// Path-dependent preparation, excluding source acquisition and Scroll.
    pub(super) prepare: Duration,
    /// The capture already composed the CPU picture during acquisition.
    pub(super) unmeasured_readback: bool,
}

/// Unsent encoder inputs and their optional scroll reference. Sent packets
/// belong exclusively to Flow, including across encoder restarts.
#[derive(Default)]
pub(super) struct References {
    pub(super) inputs: VecDeque<Submission>,
    pub(super) pending: bool,
    pub(super) previous: Option<Frame>,
}

impl References {
    /// `scrolls`: the picture is one that scroll copies work on.
    /// `reference`: a copy of it is worth keeping for the next one, as the
    /// watcher may use them too.
    pub(super) fn submitted(
        &mut self,
        input: Submission,
        restarted: bool,
        buffered: bool,
        scrolls: bool,
        reference: Option<&Frame>,
    ) {
        if restarted {
            *self = Self::default();
            self.inputs.push_back(Submission { key: true, motion: false, ..input });
            return;
        }
        self.inputs.push_back(input);
        self.pending = buffered && scrolls;
        if let Some(frame) = reference {
            if let Some(old) = &mut self.previous
                && (old.width, old.height) == (frame.width, frame.height)
            {
                old.bgra.copy_from_slice(&frame.bgra);
            } else {
                self.previous = Some(frame.clone());
            }
        } else {
            self.previous = None;
        }
    }
}

pub(super) fn stream(
    screens: &dyn Screens,
    mut capture: Box<dyn Capture>,
    out: &ToWatcher,
    from: &FromWatcher,
    request: &Request,
) -> crate::Result<()> {
    let gpu = request.tuning.is_some_and(|t| t.acceleration == Acceleration::Auto)
        && request.quality != StreamQuality::Lossless;
    let direct = |e: &dyn Encoder| gpu && e.accepts_texture() && !e.format().full_chroma;
    // How many more times a picture that stops changing goes out. Lossless
    // is exact the first time, and makes nothing of the same picture again.
    let passes = |e: Option<&dyn Encoder>| {
        if e.is_some_and(|e| e.format().codec == VideoCodec::Lossless) { 0 } else { from.flow().passes() }
    };
    let mut times = timing::SenderTimes::default();
    let mut pace = timing::Pacer::new(Instant::now());
    let mut last_encoded = Instant::now() - Duration::from_secs(1);
    let mut applied_qp = None;
    let mut can_set_qp = true;
    let mut refs = References::default();
    // After a scroll, sharpen with small lossless strips until all rows
    // are exact. A new change can interrupt after any strip.
    let mut exact_rows: Option<usize> = None;
    let mut encoder: Option<Box<dyn Encoder>> = None;
    // A simultaneous resize invalidates even a pending backend retry.
    let mut encoder_size = None;
    let mut refine = 0;
    // The encoder is sharpening a still picture.
    let mut sharpening = false;
    let mut told: Option<String> = None;
    let mut last_sent = Instant::now();
    let mut pointer_told = None;
    // The picture changed since it was last sent.
    let mut dirty = false;
    let mut trail = Vec::with_capacity(POINTER_TRAIL);
    let mut monitors_told = None;
    if request.match_screen {
        capture.match_screen(request.most);
    }
    let mut source_hz = capture.refresh_hz();
    let mut policy = policy::Policy::new(request, source_hz);
    from.flow().set_fps(policy.effective());
    // At a fixed rate the still picture goes out again in every slot, so
    // the encoder, link and viewer never slow down and motion starts at
    // full rate. Only real work (not a repeat) restarts the refinement wait.
    let fixed = policy::fixed(request);
    let mut last_work = last_encoded;
    while !from.done.load(Ordering::SeqCst) {
        if last_sent.elapsed() >= IDLE_EVERY {
            out.put(&ScreenUpdate::Idle)?;
            last_sent = Instant::now();
        }
        if request.tuning.is_some()
            && let Some(enc) = &encoder
        {
            times.report(from, out, &policy, enc.engine())?;
        }
        let thumbnails = std::mem::take(&mut *from.thumbnails_ready.lock().unwrap_or_else(|e| e.into_inner()));
        for (monitor, png) in thumbnails {
            out.put(&ScreenUpdate::Thumbnail { monitor, png })?;
        }
        let asked = from.monitor.lock().unwrap_or_else(|e| e.into_inner()).0.take();
        if let Some(i) = asked {
            if i != capture.showing()
                // Kept on the one showing if the other can't be captured.
                && let Ok(other) = screens.capture(Some(i))
            {
                // The one left goes back to its own display mode.
                drop(std::mem::replace(&mut capture, other));
                if request.match_screen {
                    capture.match_screen(request.most);
                }
                // A different monitor is a new prediction chain even at
                // the same resolution and refresh. Drop unsent work only.
                encoder = None;
                refs = References::default();
                source_hz = capture.refresh_hz();
                policy = policy::Policy::new(request, source_hz);
                from.new_generation(&mut policy);
                encoder_size = None;
                monitors_told = None;
                *from.area.lock().unwrap_or_else(|e| e.into_inner()) = capture.area();
                from.keyframe.store(true, Ordering::SeqCst);
                dirty = false;
                refine = 0;
                exact_rows = None;
            }
            from.monitor_switched();
        }
        if from.rematch.swap(false, Ordering::SeqCst) {
            capture.match_screen(request.most);
        }
        if pace.wait(from) {
            continue;
        }
        let gap = from.flow().period();
        let early_poll = pace.early_poll(Instant::now());
        let mut rollback = false;
        if let Some(enc) = &mut encoder {
            // Drain completed outputs before capturing, switching codecs or
            // spending another credit. Preserve the original keyframe flag.
            if let Some(oldest) = refs.inputs.front_mut() {
                let start = Instant::now();
                let result = enc.pending();
                // Charge a poll once to the oldest input, never the time
                // spent waiting for credit or submitting subsequent frames.
                oldest.local += start.elapsed();
                match result {
                    Ok(late) if !late.is_empty() => {
                        refs.pending = false;
                        let input = refs.inputs.pop_front().expect("outstanding picture");
                        if request.tuning.is_some() {
                            times.report(from, out, &policy, enc.engine())?;
                        }
                        let start = pace.before_send(gap);
                        from.sent(start, late.len(), input, Some(enc.engine()));
                        let (w, h) = encoder_size.expect("active encoder");
                        send_video(out, w, h, input.key, enc.format(), late)?;
                        policy.published();
                        times.send.add(start.elapsed());
                        last_sent = Instant::now();
                        continue;
                    }
                    Ok(_) if early_poll => continue,
                    Ok(_) if refs.pending && last_encoded.elapsed() < Duration::from_millis(100) => {
                        // We have credit, the capture slot is due, and only
                        // the outstanding picture prevents further work.
                        let wait = Instant::now();
                        from.wake.wait(Duration::from_millis(2));
                        oldest.local += wait.elapsed();
                        continue;
                    }
                    Ok(_) => {
                        refs.pending = false;
                        from.no_scroll.store(true, Ordering::SeqCst);
                        refs.previous = None;
                    }
                    Err(e) => {
                        if !policy.encoder_failed(&**enc) {
                            return Err(e.into());
                        }
                        encoder = None;
                        dirty = true;
                        continue;
                    }
                }
            }
            let reason = from.credits().observe(&mut policy, enc.format());
            if let Some(reason) = reason {
                if policy.retry(enc.format(), reason) {
                    encoder = None;
                    dirty = true;
                } else if reason == Fallback::Decoder {
                    return Err(PlatformError::Unsupported.into());
                }
            } else if policy.rollback_due(Instant::now()) {
                rollback = true;
                dirty = true;
            }
            from.flow().set_fps(policy.effective());
        }
        let monitors = (capture.monitors(), capture.showing());
        if monitors_told.as_ref() != Some(&monitors) {
            let (list, showing) = &monitors;
            let showing = u8::try_from(*showing).unwrap_or(0);
            let list = list
                .iter()
                .take(usize::from(u8::MAX))
                .map(|m| Monitor { place: m.place.filter(|_| request.places), ..*m })
                .collect();
            out.put(&ScreenUpdate::Monitors { showing, monitors: list })?;
            monitors_told = Some(monitors);
        }
        trail.clear();
        trail.extend(from.pointer.lock().unwrap_or_else(|e| e.into_inner()).iter().copied());
        capture.pointer_put_at(&trail);
        // A fixed rate waits for a new picture until the next slot, so it
        // follows the source's own refresh; none by then is a repeat. A
        // single look per slot would alias against a source at the same
        // rate, seeing one picture twice and skipping the next.
        let start = Instant::now();
        let slot_end = pace.deadline() + gap;
        let timeout = if fixed {
            slot_end.saturating_duration_since(start)
        } else if !refs.inputs.is_empty() || refine > 0 {
            gap.min(Duration::from_millis(33))
        } else {
            Duration::from_millis(100)
        };
        let held = dirty && capture.size().is_some();
        let changed = if held {
            false
        } else if fixed {
            next_by(capture.as_mut(), slot_end, &from.wake)?
        } else {
            capture.next(timeout)?
        };
        let end = Instant::now();
        let timed_out = fixed && !changed && !held && end + Duration::from_micros(500) >= slot_end;
        if changed {
            times.capture.add(start.elapsed());
            if let Some(interval) = capture.frame_interval() {
                times.source.add(interval);
            }
        }
        // Even a pointer-only wake consumes this slot; the next deadline
        // provides the anti-spin bound without another acquisition timeout.
        // At a fixed rate the slots follow one another: the next starts
        // where this one ends, after a new picture or a repeat, and none is
        // skipped for a picture that came late in its slot.
        if !fixed {
            pace.advance(end, gap);
        } else if changed || held || timed_out {
            pace.due(fixed_next(slot_end, end, gap));
        }
        // The monitor moves or changes size with its display mode: input
        // follows it.
        *from.area.lock().unwrap_or_else(|e| e.into_inner()) = capture.area();
        let status = capture.unavailable().map(str::to_owned);
        if status != told {
            out.put(&ScreenUpdate::Status(status.clone().unwrap_or_default()))?;
            if status.is_none() {
                from.keyframe.store(true, Ordering::SeqCst);
            }
            told = status;
            last_sent = Instant::now();
        }
        let recent = |at: &Mutex<Option<Instant>>| {
            at.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < MOVING)
        };
        let stand_in = match capture.stand_in_pointer() {
            // The watcher is moving the pointer and the real one isn't
            // following (Windows refused the input, or the pointer is
            // hidden): it keeps its own, showing why when it can.
            None if recent(&from.moved_at) && !capture.pointer_follows() => {
                Some(if recent(&from.refused_at) { PointerShape::NotAllowed } else { PointerShape::Arrow })
            }
            shape => shape,
        };
        if pointer_told != Some(stand_in) {
            out.put(&ScreenUpdate::Pointer(stand_in))?;
            pointer_told = Some(stand_in);
        }
        if changed {
            dirty = true;
            refine = passes(encoder.as_deref());
        }
        let idle_slot = timed_out && encoder.as_ref().is_some_and(|e| e.format().codec != VideoCodec::Lossless);
        let Some((width, height)) = capture.size().filter(|_| told.is_none()) else {
            dirty = false;
            continue;
        };
        if from.flow().waiting(Instant::now()) {
            continue;
        }
        let mut key = from.keyframe.swap(false, Ordering::SeqCst);
        let recent_input = from.input_at.lock().unwrap_or_else(|e| e.into_inner()).map(|t| t.elapsed());
        let since_change = if exact_rows.is_some_and(|r| r > 0) { Duration::MAX } else { last_work.elapsed() };
        let quiet = recent_input.unwrap_or(Duration::MAX).min(since_change);
        let (mut qp, limit) = {
            let flow = from.flow();
            (flow.motion_qp(), flow.limited_by())
        };
        let mut repeat = false;
        let still = if dirty {
            dirty = false;
            false
        } else if !key && refine > 0 && from.flow().can_refine(quiet) {
            if let Some(row) = exact_rows
                && let Some(frame) = capture.cpu_frame()
                && let Some((packet, next)) = scroll::refine(frame, row)
            {
                last_encoded = pace.before_send(gap);
                last_work = last_encoded;
                from.sent(last_encoded, packet.len(), Submission::default(), None);
                out.put(&ScreenUpdate::Scroll(packet))?;
                times.send.add(last_encoded.elapsed());
                exact_rows = Some(next);
                if next >= frame.height as usize {
                    refine = 0;
                }
                last_sent = Instant::now();
                continue;
            }
            qp = from.flow().refine_qp(refine);
            refine -= 1;
            true
        } else if !key && idle_slot {
            // The same picture at the motion quantizer: the sharp picture is
            // the reference and nothing is left to code, a few hundred bytes.
            // At the sharp quantizer the encoder codes its own noise again
            // in every repeat (about 60 KB at 1920x1080), as sharp.
            repeat = true;
            false
        } else if !key {
            continue;
        } else {
            // Asked for a keyframe of a picture that hasn't changed: as
            // sharp as it was, though repeats went back to motion's.
            sharpening || refine == 0
        };
        let (w, h) = video_size(width, height, Some(request.most));
        let refresh = capture.refresh_hz();
        if encoder_size.is_some_and(|size| size != (w, h)) || refresh != source_hz {
            encoder = None;
            source_hz = refresh;
            policy = policy::Policy::new(request, source_hz);
        }
        // Some transforms always keep one input. Abandon only unsent
        // inputs, and only after a new encoder has successfully opened.
        let switched = encoder.as_mut().is_some_and(|enc| {
            if rollback {
                policy.rollback(screens, enc, (w, h))
            } else {
                !key && !still && !repeat && policy.try_software(screens, enc, (w, h), limit, Instant::now())
            }
        });
        if encoder.is_none() || switched {
            if encoder_size.is_some() {
                from.new_generation(&mut policy);
                qp = from.flow().motion_qp();
            }
            if encoder.is_none() {
                encoder = Some(policy.open(screens, w, h)?);
                encoder_size = Some((w, h));
            }
            let enc = encoder.as_ref().expect("active encoder");
            from.flow().set_fps(policy.effective());
            capture.set_gpu(direct(enc.as_ref()) || policy.lazy_capture());
            if request.tuning.is_some() {
                times.reported = None;
                times.report(from, out, &policy, enc.engine())?;
            }
            refs = References::default();
            exact_rows = None;
            sharpening = false;
            applied_qp = None;
            can_set_qp = true;
            key = true;
        }
        if key {
            // Even on a static screen a new decoder may need more than
            // the first packet before it can display its first picture.
            refine = passes(encoder.as_deref());
        }
        let enc = encoder.as_mut().expect("just made");
        if still != sharpening {
            enc.sharpen(still);
            applied_qp = None;
            sharpening = still;
        }
        // A requested keyframe of a still desktop keeps the sharp setting.
        if key && still && qp.is_some() {
            qp = Some(4);
        }
        if let Some(qp) = qp
            && can_set_qp
            && applied_qp != Some(qp)
        {
            if enc.set_qp(qp) {
                applied_qp = Some(qp);
            } else {
                // A driver can accept only one half. Restore Best on
                // both and adapt cadence alone for this encoder.
                enc.sharpen(still);
                can_set_qp = false;
                from.flow().fixed_quality();
                eprintln!("otherdesk: encoder refused QP {qp}, using frame pacing");
            }
        }
        last_encoded = Instant::now();
        if !repeat {
            last_work = last_encoded;
        }
        // Keep the private GPU copy during a texture -> software trial.
        // CPU readback then happens here, not inside next/AcquireNextFrame.
        // An already composed frame cannot prove how much readback cost.
        let unmeasured_readback = policy.lazy_capture() && capture.frame().is_some();
        let texture = if direct(enc.as_ref()) { capture.texture(w, h) } else { None };
        let conversion = texture.as_ref().and_then(|_| capture.conversion_time());
        let frame = if texture.is_none() { capture.cpu_frame() } else { None };
        let prepare = last_encoded.elapsed();
        // Only a native-size frame with a known video reference works.
        // A buffering codec (or a receiver that lost sync) stays on video.
        // A repeat of exact rows can only be another copy, a few bytes:
        // video would put the lossy picture from before the scroll back.
        let use_scroll = qp.is_some()
            && enc.format().codec == VideoCodec::H264
            && (width, height) == (w, h)
            && frame.is_some_and(scroll::supported)
            && !from.no_scroll.load(Ordering::SeqCst);
        let can_copy = use_scroll && from.credits().can_scroll();
        if can_copy
            && let Some(frame) = frame
            && !key
            && !still
            && (!repeat || exact_rows.is_some())
            && let Some(old) = &mut refs.previous
            && let Some((packet, moved)) = scroll::encode(old, frame, exact_rows.is_some())
        {
            if exact_rows == Some(frame.height as usize) {
                refine = 0;
            } else if moved {
                exact_rows = Some(0);
            }
            if !repeat {
                old.bgra.copy_from_slice(&frame.bgra);
            }
            let input = Submission { motion: !repeat, cost: last_encoded.elapsed(), ..Default::default() };
            let send = if repeat { Instant::now() } else { pace.before_send(gap) };
            from.sent(send, packet.len(), input, None);
            out.put(&ScreenUpdate::Scroll(packet))?;
            times.send.add(send.elapsed());
            last_sent = Instant::now();
            continue;
        }
        if repeat && exact_rows.is_some() {
            continue;
        }
        exact_rows = None;
        let start = Instant::now();
        let result = match (&texture, frame) {
            (Some(f), _) => enc.encode_video(f, key),
            (_, Some(f)) => enc.encode(f, key),
            _ => {
                from.keyframe.store(true, Ordering::SeqCst);
                continue;
            }
        };
        let data = match result {
            Ok(data) => data,
            Err(e) => {
                if !policy.encoder_failed(&**enc) {
                    return Err(e.into());
                }
                encoder = None;
                dirty = true;
                continue;
            }
        };
        let local = start.elapsed();
        times.encode.add(local);
        if let Some(cost) = conversion.or_else(|| enc.conversion_time()) {
            times.conversion.add(cost);
        }
        if data.is_empty() && enc.format().codec == VideoCodec::Lossless {
            // Nothing changed, rather than a picture held back.
            continue;
        }
        let restarted = enc.take_restart();
        let motion = !key && !still && !repeat && limit != Some(otherdesk_proto::StreamLimit::Hidden);
        let input = Submission { key, motion, cost: last_encoded.elapsed(), local, prepare, unmeasured_readback };
        let reference = frame.filter(|_| use_scroll && from.credits().may_scroll());
        refs.submitted(input, restarted, data.is_empty(), use_scroll, reference);
        if restarted || (texture.is_some() && !enc.accepts_texture()) {
            // A device error can switch the same encoder to system memory.
            from.new_generation(&mut policy);
            refine = from.flow().passes();
            capture.set_gpu(direct(enc.as_ref()));
            policy.fallback = Some(Fallback::Encoder);
            applied_qp = None;
            can_set_qp = true;
            sharpening = false;
        }
        if !data.is_empty() {
            let input = refs.inputs.pop_front().expect("submitted picture");
            if request.tuning.is_some() {
                times.report(from, out, &policy, enc.engine())?;
            }
            // A repeat follows a slot without change: nothing to space from,
            // and the next moving picture must not wait behind it.
            let send = if repeat { Instant::now() } else { pace.before_send(gap) };
            from.sent(send, data.len(), input, Some(enc.engine()));
            send_video(out, w, h, input.key, enc.format(), data)?;
            policy.published();
            times.send.add(send.elapsed());
            last_sent = Instant::now();
        } else if refs.inputs.len() >= 16 {
            if !policy.encoder_failed(&**enc) {
                return Err(PlatformError::Unsupported.into());
            }
            encoder = None;
            dirty = true;
        } else {
            pace.buffered(Instant::now());
        }
    }
    Ok(())
}

/// Where a fixed rate's next slot starts, after one that should have ended
/// at `slot_end` ended at `end`: on the grid, so a late wake is made up in
/// the next slot, unless it is half a slot late or more.
pub(super) fn fixed_next(slot_end: Instant, end: Instant, gap: Duration) -> Instant {
    if end.saturating_duration_since(slot_end) < gap / 2 { slot_end } else { end }
}

/// The longest a capture's own wait may overrun its timeout. DXGI waits in
/// whole milliseconds on the system timer, which ticks every 15.6 ms unless
/// a program raises its resolution, and Windows 11 ignores that for
/// programs out of sight, as a host often is.
pub(super) const CAPTURE_TICK: Duration = Duration::from_micros(16_625);

/// A new picture before `end`, waiting no later. The capture waits by
/// itself only while its timer can't overrun `end`; for the rest it is
/// asked every millisecond, between waits on the precise timer.
pub(super) fn next_by(
    capture: &mut dyn Capture,
    end: Instant,
    clock: &impl timing::Clock,
) -> otherdesk_platform::Result<bool> {
    loop {
        let left = end.saturating_duration_since(clock.now());
        if left > CAPTURE_TICK {
            if capture.next(left - CAPTURE_TICK)? {
                return Ok(true);
            }
            continue;
        }
        if capture.next(Duration::ZERO)? {
            return Ok(true);
        }
        if left.is_zero() {
            return Ok(false);
        }
        clock.pause(left.min(Duration::from_millis(1)));
    }
}

pub(super) fn send_video(
    out: &ToWatcher,
    width: u32,
    height: u32,
    keyframe: bool,
    format: VideoFormat,
    data: Vec<u8>,
) -> crate::Result<()> {
    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
        return Err(crate::Error::Protocol);
    };
    out.put(&ScreenUpdate::Video { width, height, keyframe, format, data })?;
    Ok(())
}
