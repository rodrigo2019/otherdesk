# Run the current model against the tagged sender without checking it out or
# compiling the old platform, codecs or wire protocol. Run from the repo root.
$ErrorActionPreference = 'Stop'
$source = git show v0.4.0:crates/otherdesk-core/src/screen/adaptive.rs
if ($LASTEXITCODE -ne 0) { throw 'The local v0.4.0 tag is required' }
$test = (Resolve-Path 'crates/otherdesk-core/src/screen/simulation/transport.rs').Path
$target = New-Item -ItemType Directory -Force -Path 'target'
$exe = Join-Path $target.FullName 'bench_flow_040.exe'

# v0.4.0 passed the requested ceiling to period instead of the constructor.
# Keep the constants and Adaptive variants from that tag; do not patch Flow.
@"
#[derive(Clone,Copy,Debug,PartialEq)] enum Adaptive { Off, Detail, Motion }
const MOST_IN_FLIGHT: u8 = 3;
const REFINE: u32 = 3;
mod adaptive {
$($source -join "`n")
}
struct Flow(adaptive::Flow, u32);
impl Flow {
    fn new(mode: Adaptive, credits: u8, fps: u32) -> Self { Self(adaptive::Flow::new(mode, credits), fps) }
    fn period(&self) -> std::time::Duration { self.0.period(self.1) }
}
impl std::ops::Deref for Flow {
    type Target = adaptive::Flow;
    fn deref(&self) -> &Self::Target { &self.0 }
}
impl std::ops::DerefMut for Flow {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 }
}
// Approximate the old last_encoded + period scheduling rule. Both runs
// use the same idealized credit wakeups rather than real capture or sleep.
mod timing {
    use std::time::{Instant, Duration};
    pub struct Pacer(Instant);
    impl Pacer {
        pub fn new(now: Instant) -> Self { Self(now) }
        pub fn deadline(&self) -> Instant { self.0 }
        pub fn advance(&mut self, now: Instant, period: Duration) { self.0 = now + period; }
    }
}
#[path=r"$test"] mod transport;
"@ | rustc --edition=2024 --test - --crate-name bench_flow_040 -o $exe
if ($LASTEXITCODE -ne 0) { throw 'Could not compile the v0.4.0 Flow model' }
& $exe 'transport::' --include-ignored --nocapture --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'The v0.4.0 Flow model failed' }
