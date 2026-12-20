//! A preference, not a capability: every new MFT still has to work.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{MAX_SKEW, VideoFormat, gpu};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Backend {
    Texture,
    HardwareMemory,
    Software,
}

/// A GPU frame and a CPU-readable picture have different completion costs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Work {
    Encode { quality: bool },
    DecodeVideo,
    DecodeCpu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub work: Work,
}

const SAMPLES: usize = 8;
pub(super) const BUDGET: Duration = Duration::from_millis(250);

/// Shared absolute deadlines: reserve the last 100 ms for the H.264
/// software reference if neither hardware path met the frame budget.
/// Synchronous driver activation/release cannot be interrupted.
const SELECTION_BUDGET: Duration = Duration::from_millis(600);

pub(super) fn window(start: Instant, now: Instant, backend: Backend) -> Option<Instant> {
    let until = start
        + match backend {
            Backend::Texture => BUDGET,
            Backend::HardwareMemory => BUDGET * 2,
            Backend::Software => SELECTION_BUDGET,
        };
    // Skip only this candidate if there's no time for warm-up and samples.
    (until.saturating_duration_since(now) >= Duration::from_millis(25)).then_some(until)
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Metrics {
    latency: [Duration; SAMPLES],
    pub count: usize,
    /// Maximum pictures still outstanding after collecting a submission.
    pub held: usize,
}

impl Metrics {
    pub fn record(&mut self, elapsed: Duration, outstanding: usize, output: bool) {
        self.held = self.held.max(outstanding);
        if output && self.count < SAMPLES {
            self.latency[self.count] = elapsed;
            self.count += 1;
        }
    }

    pub fn done(&self) -> bool {
        self.count == SAMPLES
    }

    pub fn p95(&self) -> Duration {
        let mut times = self.latency;
        times[..self.count].sort_unstable();
        if self.count == 0 { Duration::MAX } else { times[(self.count * 95).div_ceil(100) - 1] }
    }

    pub fn cost(&self, fps: u32) -> Duration {
        self.p95().saturating_add(Duration::from_secs_f64(self.held as f64 / f64::from(fps)))
    }

    pub fn timely(&self, fps: u32) -> bool {
        self.held == 0 && self.count >= 3 && self.cost(fps) <= Duration::from_secs_f64(1.0 / f64::from(fps))
    }

    pub fn usable(&self) -> bool {
        self.count >= 2 && self.held <= MAX_SKEW
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Choice {
    pub backend: Backend,
    pub metrics: Metrics,
}

/// Probe in preference order, retaining alternatives for when a hardware
/// session cannot be reopened. Never choose a candidate just for opening.
pub(super) fn rank(fps: u32, candidates: impl Iterator<Item = Choice>) -> Vec<Choice> {
    let mut choices = Vec::new();
    for choice in candidates.filter(|c| c.metrics.usable()) {
        choices.push(choice);
        if choice.metrics.timely(fps) {
            break;
        }
    }
    choices.sort_by_key(|c| c.metrics.cost(fps));
    // The probe can't tell hardware from software. Its flat picture flatters
    // software, which pays for detail: on a screen of text it is several
    // times slower, where hardware costs the same. And a quarter of a
    // second is too short for the clocks of a GPU at rest, or of a hot
    // computer, to come up: hardware that encodes a picture in 7 ms once
    // streaming can take 70 to 115 ms here. So hardware that works comes
    // first; the stream compares them on real pictures and tries software
    // if hardware can't keep up.
    if let Some(i) = choices.iter().position(|c| c.backend != Backend::Software)
        && let Some(sw) = choices.iter().position(|c| c.backend == Backend::Software)
        && sw < i
    {
        let hardware = choices.remove(i);
        choices.insert(sw, hardware);
    }
    choices
}

struct Entry {
    key: Key,
    choice: Arc<Choice>,
    generation: u64,
    until: Instant,
}

static CACHE: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

impl Choice {
    /// A newer choice may even name the same backend. Compare and remove
    /// under one lock, without holding it while opening or running an MFT.
    pub fn invalidate(self: &Arc<Self>) -> bool {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(i) = cache.iter().position(|e| Arc::ptr_eq(&e.choice, self)) else { return false };
        cache.remove(i);
        true
    }
}

impl Key {
    pub fn lookup(self) -> Option<Choice> {
        self.preference().map(|choice| *choice)
    }

    pub fn preference(self) -> Option<Arc<Choice>> {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let generation = gpu::generation();
        cache.retain(|e| e.generation == generation && e.until > now);
        cache.iter().find(|e| e.key == self).map(|e| e.choice.clone())
    }

    pub fn remember(self, backend: Backend, metrics: Metrics) {
        self.store(backend, metrics, true);
    }

    /// Don't overwrite a decision published while probing or restarting.
    pub fn remember_encoder(self, backend: Backend, metrics: Metrics) -> Option<Arc<Choice>> {
        self.store(backend, metrics, false)
    }

    fn store(self, backend: Backend, metrics: Metrics, replace: bool) -> Option<Arc<Choice>> {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let generation = gpu::generation();
        if !replace && cache.iter().any(|e| e.key == self && e.generation == generation && e.until > now) {
            return None;
        }
        cache.retain(|e| e.key != self);
        if cache.len() >= 32 {
            cache.remove(0);
        }
        let ttl = if metrics.count == 0 { 15 } else { 300 };
        let choice = Arc::new(Choice { backend, metrics });
        cache.push(Entry { key: self, choice: choice.clone(), generation, until: now + Duration::from_secs(ttl) });
        Some(choice)
    }

    #[cfg(test)]
    pub fn invalidate(self) {
        CACHE.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.key != self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured(backend: Backend, times: &[u64], held: usize) -> Choice {
        let mut metrics = Metrics::default();
        for &ms in times {
            metrics.record(Duration::from_millis(ms), held, true);
        }
        Choice { backend, metrics }
    }

    #[test]
    fn no_output_or_unbounded_retention_never_wins() {
        let choices = rank(
            120,
            [
                measured(Backend::Texture, &[], 1),
                measured(Backend::HardwareMemory, &[1, 1, 1], MAX_SKEW + 1),
                measured(Backend::Software, &[7, 8, 9], 0),
            ]
            .into_iter(),
        );
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].backend, Backend::Software);
    }

    #[test]
    fn slow_texture_probe_leaves_a_bounded_memory_probe() {
        let start = Instant::now();
        let ready = start + Duration::from_millis(425);
        assert!(window(start, ready, Backend::Texture).is_none());
        assert_eq!(window(start, ready, Backend::HardwareMemory).unwrap() - ready, Duration::from_millis(75));
    }

    #[test]
    fn exhausted_hardware_windows_still_allow_a_measured_software_reference() {
        let start = Instant::now();
        let now = start + Duration::from_millis(500);
        let candidates = [Backend::Texture, Backend::HardwareMemory, Backend::Software];
        let mut remaining = candidates.into_iter().filter_map(|b| window(start, now, b).map(|end| (b, end)));
        let end = start + Duration::from_millis(600);
        assert_eq!(remaining.next(), Some((Backend::Software, end)));
        assert_eq!(remaining.next(), None);
        assert!(window(start, end, Backend::Software).is_none());
        let slow = measured(Backend::Texture, &[56, 57], 1);
        let single = measured(Backend::Software, &[12], 0);
        let sampled = measured(Backend::Software, &[12, 13], 0);
        assert_eq!(rank(60, [slow, single].into_iter())[0].backend, Backend::Texture);
        // Measured software is the reference if hardware can't be reopened.
        let ranked = rank(60, [slow, sampled].into_iter());
        assert_eq!(ranked.iter().map(|c| c.backend).collect::<Vec<_>>(), [Backend::Texture, Backend::Software]);
    }

    #[test]
    fn retention_and_tail_latency_cost_more_than_a_fast_median() {
        let candidates = [
            measured(Backend::Texture, &[1, 2, 1, 1], 1),
            measured(Backend::HardwareMemory, &[2, 1, 15, 1], 0),
            measured(Backend::Software, &[6, 7, 6, 7], 0),
        ];
        assert_eq!(rank(60, candidates.into_iter())[0].backend, Backend::HardwareMemory);
        // Even where software probes faster: it does on a flat picture.
        assert_ne!(rank(120, candidates.into_iter())[0].backend, Backend::Software);
        // Hardware with its clocks down still comes first.
        let cold = [measured(Backend::HardwareMemory, &[84, 70, 115, 99], 1), candidates[2]];
        assert_eq!(rank(120, cold.into_iter())[0].backend, Backend::HardwareMemory);
        // Not hardware that holds pictures back.
        let stuck = [measured(Backend::HardwareMemory, &[8, 9, 8, 9], MAX_SKEW + 1), candidates[2]];
        assert_eq!(rank(120, stuck.into_iter())[0].backend, Backend::Software);
    }

    #[test]
    fn concurrent_decision_survives_a_late_restart() {
        let key = Key {
            format: VideoFormat::default(),
            width: 640,
            height: 360,
            fps: 76,
            work: Work::Encode { quality: false },
        };
        let failed = key.remember_encoder(Backend::Texture, Metrics::default()).unwrap();
        assert!(failed.invalidate());
        // Another Auto stream finishes its probe while the fallback opens.
        let current = key.remember_encoder(Backend::Texture, Metrics::default()).unwrap();
        assert!(key.remember_encoder(Backend::HardwareMemory, Metrics::default()).is_none());
        assert!(!failed.invalidate());
        assert!(Arc::ptr_eq(&key.preference().unwrap(), &current));
        assert!(current.invalidate());
    }

    #[test]
    fn preferences_are_local_to_the_exact_stream_and_can_be_invalidated() {
        let key = Key {
            format: VideoFormat::default(),
            width: 714,
            height: 344,
            fps: 87,
            work: Work::Encode { quality: false },
        };
        key.remember(Backend::Texture, Metrics::default());
        assert_eq!(key.lookup().unwrap().backend, Backend::Texture);
        assert!(Key { fps: 60, ..key }.lookup().is_none());
        assert!(Key { width: 800, ..key }.lookup().is_none());
        assert!(Key { work: Work::Encode { quality: true }, ..key }.lookup().is_none());
        let cpu = Key { work: Work::DecodeCpu, ..key };
        let video = Key { work: Work::DecodeVideo, ..key };
        assert!(cpu.lookup().is_none() && video.lookup().is_none());
        cpu.remember(Backend::Software, Metrics::default());
        assert!(video.lookup().is_none());
        video.remember(Backend::Texture, Metrics::default());
        assert_eq!(cpu.lookup().unwrap().backend, Backend::Software);
        cpu.invalidate();
        assert_eq!(video.lookup().unwrap().backend, Backend::Texture);
        video.invalidate();
        assert!(Key { format: VideoFormat { full_chroma: true, ..key.format }, ..key }.lookup().is_none());
        key.invalidate();
        assert!(key.lookup().is_none());
    }
}
