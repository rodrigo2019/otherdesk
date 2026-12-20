# Developing Otherdesk

Building, running from source and releasing. What the app does is in the
[guide](GUIDE.md).

## Running from source

You need [rustup](https://rustup.rs); it installs the Rust version this repo pins
(1.99.1, the same as Rune's) the first time you build. On Windows, also the
Visual Studio C++ build tools rustup asks for; on ARM64, their "C++ Clang tools
for Windows" too, with clang on PATH (`scripts/installer.ps1` finds it).

Run it on each computer:

```sh
cargo run -p otherdesk-app
```

Otherdesk sits in the tray. Its window lists the computers it finds on the
local network; press **Pair** on one, check that both screens show the same
6-digit code, and confirm on both. From then on the two reconnect on their own
whenever both are running, and whatever text, image, file or folder you copy
on one can be pasted on the other. Windows asks once whether to let Otherdesk through the
firewall: allow it on private networks.

Without a window (for a server, or to run a second copy on the same machine
with its own data folder):

```sh
OTHERDESK_HOME=/tmp/second cargo run -p otherdesk -- run
```

Type `help` there for its commands; `--no-clipboard` keeps that copy off the
clipboard. To try two copies on one computer without the firewall asking, add
`--local` to both (they listen on 127.0.0.1 only and skip discovery) and pair
them with `connect 127.0.0.1:PORT`.

## Measuring adaptive streaming

### Reference frame pacing benchmark

The `cadence` test runs with the regular tests and needs no screen, codec
or second computer. It runs the sender's real flow control and frame rate
policy in virtual time against a modeled host, link and 120 Hz viewer.
Each scenario runs eight times with different random delays and display
phases, and every run of the test gives the same numbers. To see its
report:

```powershell
cargo test --locked -p otherdesk-core --lib cadence -- --nocapture
```

Each scenario plays a 1.5 s animation after 1 s of stillness, five times.
It reports frames shown per second over the animation (`fps`, the mean
of the runs, and `low`, the lowest), over its first 300 ms (`start`) and
over the session's first 300 ms (`first`), the longest time one picture
stays on screen, the share of pictures held for more than one refresh, and
the delay from a picture appearing on the host's screen to the viewer's
screen showing it: the mean over each animation's first 300 ms, the mean,
the 95th percentile and the worst. It also counts target rate changes.
Scenarios cover a fast LAN, slow clocks after idle, brief GPU stalls,
uneven arrival, Wi-Fi, an encoder or decoder too slow for 90 fps and a
link near its limit. The test fails when a scenario misses its bar for
frames shown, worst gap, 95th percentile or worst delay. Set
`CADENCE_SLOWEST=1` to list the slowest pictures. Set `CADENCE_TRACE=1` to print when the target rate and the policy's
ceiling change. The model leaves out real codecs, transport and display
timing, so confirm a change that moves these numbers on two computers.

### Motion start benchmark

The ignored `motion_start` test plays the same kind of animation through
the real pipeline on one computer: two paired nodes on localhost, the real
sender loop, transport, flow control, frame rate policy and viewer. A
scripted 1920×1080, 120 Hz screen stays still for a second and then moves
for 1.5 s, six times, either scrolling text or dragging a window of text
sideways. Every picture carries its number in its top rows, so the viewer
can tell which picture it shows and since when. By default the codecs are
stand-ins with the timing of a hardware codec: warm, with clocks that slow
down after stillness, and one too slow for 120 fps. The test fails when
one of them misses its bar.

```powershell
cargo test --locked --release -p otherdesk-core --lib -- --ignored --nocapture --test-threads=1 motion_start::motion_start
```

It reports, for each animation, frames shown per second over all of it
(`fps`) and over its first 300 ms (`start`), the longest gap between two
pictures, the share of pictures held for more than one and a half
refreshes, and the delay from a picture appearing to the viewer having
it: mean, 95th percentile and worst. Settings, as environment variables:

- `MOTION_START_CODEC=real` uses this computer's H.264 encoder and
  decoder. Their timing follows the computer's state (other work, heat,
  power): compare two builds in alternating runs, never one run each.
- `MOTION_START_SMOOTH=1` streams with the Smooth profile (what most
  people who want 120 fps use); otherwise the default profile at 120 fps.
- `MOTION_START_CONTENT=scroll` or `window` plays only that animation.
- `MOTION_START_MODES=detail` or `motion` plays only that adaptive mode
  (all three by default).
- `MOTION_START_TRACE=1` adds, for each animation, the encodes during the
  still second before it, when the first picture arrived, every gap over
  2.5 refreshes and the first eight encodes.
- `MOTION_START_SLEEP=1` lets the codecs idle while the screen is still,
  as before 0.5.2, to compare with keeping them awake.

The ignored `encoder_after_stillness` test times this computer's encoder
alone over the first pictures after a still second, and
`encoder_at_each_rate` times it until each picture comes out when it is
asked for 120, 90 and 60 pictures a second. 120 fps needs a picture in
8.3 ms; a laptop that heats up or saves power can make its encoder slower
for a while, and the stream then runs at 60 or 90.

On Windows use a non-sensitive 1920×1080 RGB or RGBA PNG with text and a
working H.264 encoder and decoder. The ignored test reads only the PNG.
In PowerShell run

```powershell
$env:OTHERDESK_BENCH_SCREEN = 'C:\test\text.png'
$env:OTHERDESK_BENCH_FIXED = '1'
cargo test --locked --release -p otherdesk-core --lib -- --ignored --nocapture adaptive_link
```

The test scrolls at 300 pixels per second, with the top and bottom 10%
fixed when `OTHERDESK_BENCH_FIXED` is set. Set `OTHERDESK_BENCH_VIDEO_ONLY`
to bypass scroll updates and isolate pacing. Unset both variables for a
full-screen scroll. Off, Detail and Motion correspond to **Best**, **Auto**
and **Motion** under **Advanced** → **Quality**, not to video profiles.

The test uses real encoded payloads and a simulated link with two credits.
Link p95 includes serialization, queueing and half the configured RTT.
It excludes keyframe warm-up, still refinements, codec time, input,
presentation and transport overhead. The reported fps is offered to
this simulated link. Edge PSNR samples every tenth moving frame and the
final still picture. An exact match gives infinite PSNR. Compare real
input-to-screen times on two machines before making latency claims.

To include actual processing and encrypted localhost traffic, use the
same PNG and run the test below on an otherwise idle computer.

```powershell
cargo test --locked --release -p otherdesk-core --lib -- --ignored --nocapture adaptive_loopback
```

This alternates Best and Auto in ABBA order. It marks 240 synthetic frames
at 60 Hz, counts unique pictures delivered and times them from insertion
into the in-memory capture source to the in-memory viewer. Only delivered
frames have delay samples. The display, remote input and a physical network
remain outside this measurement.

### Separating pacing from transport

These two experiments need no PNG. Run them separately from the repository
root:

```powershell
cargo test --locked --release -p otherdesk-core --lib -- --ignored --nocapture transport_model
cargo test --locked --release -p otherdesk-core --lib -- --ignored --nocapture transport_loopback
```

- `transport_model` feeds synthetic source ticks, bursts, ordered stalls
  and slow decoding into the sender's flow control. It models a 1 Gbit/s
  link, without sockets. `scripts/bench-flow-040.ps1` runs the same model
  with the local `v0.4.0` tag's flow control and approximates its scheduling.
  It does not run the old app or compare the two protocol versions on a wire.
- `transport_loopback` uses framed TCP on localhost with encryption on by
  default, fixed credits and synthetic pointer events in the reverse
  direction. The default sends 96 KiB payloads at a source rate of 60 Hz
  for five seconds, without a codec. Set `OTHERDESK_BENCH_CODEC` to `h264`
  or `lossless` on Windows to include encoding and decoding. The default
  `strict` mode drains the encoder after each input and checks the marker
  in every CPU-decoded image. It requires one output per input and may
  stall a codec that needs more inputs before returning a packet. Set
  `OTHERDESK_BENCH_FPS` to `60`, `90` or `120` and `OTHERDESK_BENCH_SECONDS`
  to `1` through `1800` to change the workload.

For a sustained H.264 run, use the production sender with a synthetic
scrolling CPU image, Noise, adaptive pacing and video-only updates. Start
with a short run before setting `OTHERDESK_BENCH_SECONDS` to `1800`:

```powershell
$env:OTHERDESK_BENCH_MODE = 'stream'
$env:OTHERDESK_BENCH_CODEC = 'h264'
$env:OTHERDESK_BENCH_NOISE = '1'
$env:OTHERDESK_BENCH_PROFILE = 'smooth'
$env:OTHERDESK_BENCH_HEIGHT = '1080'
$env:OTHERDESK_BENCH_FPS = '60'
$env:OTHERDESK_BENCH_CREDITS = '2'
$env:OTHERDESK_BENCH_SECONDS = '35'
cargo test --locked --release -p otherdesk-core --lib -- --ignored --nocapture transport_loopback
$env:OTHERDESK_BENCH_MODE = 'strict'
```

`nominal_hz` is the source rate. `adapted_hz` lists targets sampled from
sender reports. `wire_fps` counts received video packets and `decoded_fps`
counts images returned by `decode_video`, both over wall time including
codec startup and drain. `output_interval_ms` gives p50/p95/p99/max between
those images. A buffered packet returns a credit but is not an image.
Compare distinct sent IDs with nominal slots (including deliberate pacing
skips); inspect superseded inputs, pending work at shutdown, decoder
discards, restarts and changes of reported fallback reason separately.
Encoder opening attempts and failures include candidates rejected before
any frame was submitted. A change in codec rate resets decoding; a change
in pacing target alone does not.

The stream clock starts after the card and Noise connection are ready,
before worker and codec startup. First submission, first video packet read,
first image, last image before the deadline and the stop request are offsets
from that start. `shutdown_ms` measures the stop request through worker exit;
`drain_images` counts outputs at or after the requested deadline. Strict
mode opens its encoder before starting its clock.

Runs of at least three seconds also print `steady_s=[2,end)`. This fixed
window skips two seconds of startup, regardless of the first image time.
For example, a 35-second run at 60 Hz checks distinct sent source IDs
120 through 2099 against 1980 nominal slots. Steady FPS counts images
completed in the window divided by 33 seconds, with intervals only between
those completions. The two counts can differ at the boundaries. `target_hz`
includes the last reported target at the start and updates within the window.

Set `OTHERDESK_BENCH_TRACE=1` in `stream` mode to diagnose steady output
intervals strictly over 20 ms. After shutdown the test compares the same
two consecutive outputs at each boundary: source slot deadline, entry to
`Card::next` (possibly early), slot selection, synthetic picture ready,
encoder submission, packet returned, update read, decode start and image
returned. Packet to read includes sender pacing, framing, Noise, loopback
and reading; read to decode includes handoff, scheduling and decoder setup.
Buffered frames use their original submission and decode start, so those
spans include waiting for further calls. No timestamps go on the wire.

For A/B runs where Auto switches engines after warmup, optionally set
`OTHERDESK_BENCH_AFTER=15` on **both** runs. This adds a fixed `[15,end)`
comparison and uses that subset for the trace instead of `[2,end)`; the
normal steady summary stays intact. Choose an integer from 2 to seconds
minus one. Check the last reported encoder or observed decoder engine
change and the trace's backend transitions before comparing runs.

`first` and `final_crossing` count the first crossing and the one after
which the interval stays over 20 ms. `grow_ge1ms` and `shrink_ge1ms` count
changes of at least 1 ms from the preceding boundary, only for those slow
pairs. `slot_gap` separates nonadjacent source IDs. Pairs involving repeats,
buffering, skipped submissions/packets or codec transitions are `exceptional`
or `exceptional_gap`. Missed slots and captured IDs without output are counted
only between the first and last steady images. Examples are intervals in
boundary order, not stage costs or additive percentiles.

`encode_split` uses only consecutive, unbuffered pairs with valid conversion
timings on both original submissions and no internal restart in either call.
`encode_delta_ms` is the signed change in CPU conversion (BGRA to NV12 for
4:2:0) and the remaining call time, including scheduling and waits. For
measured slow pairs `larger_positive` counts which component grew more
(strictly positive, excluding ties). Missing timings are not zeros.

The reader runs independently of decoding. CPU outputs are checked against
the submission FIFO. GPU outputs are counted without readback: FIFO metadata
and keyframe flags cannot establish pixel integrity or prove which image
the GPU returned. No viewer runs and no display pressure is reported. The
worker stops after five seconds without decoder output; a separate watchdog
allows at most 15 seconds without progress or beyond the requested duration.
Even on shorter runs, a full final second without an image fails the test.
A decode error or a buffering streak beyond the production recovery limit
requires another image before the deadline. A late image during drain cannot
hide that failure. An operational encoder error retires its unsent inputs
and requires a decoded image from a replacement encoder before the deadline.
A rejected candidate or an ordinary buffered input does not trigger this rule.

Neither test measures a physical LAN, desktop capture, input injection or
presentation. A source rate is not a displayed frame rate.

## Building the setup

Building the setup needs [Inno Setup](https://jrsoftware.org/isdl.php) 6.6 or
later:

```powershell
.\scripts\installer.ps1
```

It builds both setups, each for its own processor whatever this computer's is
(`-Architecture x64` or `arm64` for one), downloads WinFsp's installer once into
`installer\deps` (checked against a pinned SHA-256) and writes the setups to
`dist\installer`. `installer\art\generate.py` draws the wizard's images.

## Releasing

Raise `version` under `[workspace.package]` in the root `Cargo.toml`, write its
notes, commit to `main`, then, from a clean checkout of that commit:

```powershell
.\scripts\release.ps1
```

[`scripts/release.ps1`](../scripts/release.ps1) runs on this computer, not in
GitHub Actions: it checks the version's notes and the updater, builds both
setups, tags the commit `v<version>`, pushes the tag and publishes the release
with `Otherdesk-<version>-x64-setup.exe`, `Otherdesk-<version>-arm64-setup.exe`,
a `.sha256` for each and the version's What's New as its notes (`gh`, signed in).
The app downloads the setup for its processor. A version with a suffix
(`0.2.0-rc1`) makes a pre-release, which the app doesn't offer.

## Versions

The version is `[workspace.package] version` in the root `Cargo.toml`, and
everything follows it: both programs' file details, `otherdesk --version`, the
setups' names, the app's **Updates** under **This computer**, and what the updater compares with GitHub's latest release. What
changed is in [CHANGELOG.md](../CHANGELOG.md) for developers and in
[docs/USER_CHANGELOG.md](USER_CHANGELOG.md) for people using it, which
the app shows as **What's new** once after an update and on GitHub as the
release's notes. [.claude/skills/version-update](../.claude/skills/version-update/SKILL.md)
is how to make a version, up to publishing it.

## How it is built

| Crate | What it does |
|---|---|
| [`otherdesk-app`](../crates/otherdesk-app) | Tray icon and settings window, built with [Rune](https://github.com/anomalyco/rune) |
| [`otherdesk`](../crates/otherdesk) | The same without a window: `otherdesk run` |
| [`otherdesk-core`](../crates/otherdesk-core) | The engine: identity, encrypted connections, discovery, pairing, clipboard, screen and file sharing |
| [`otherdesk-proto`](../crates/otherdesk-proto) | Messages peers exchange, and how they are framed on the wire |
| [`otherdesk-update`](../crates/otherdesk-update) | Updates from GitHub releases: the newest one, its setup downloaded and checked, and the hand-off to it |
| [`otherdesk-platform`](../crates/otherdesk-platform) | What Otherdesk needs from the OS: clipboard, screen capture and video, virtual desktops, drives (done for Windows), input |

Only `otherdesk-app` depends on Rune. Rune is pre-release and pinned to one
revision in the root `Cargo.toml`; to bump it, change that revision everywhere
and copy the `[patch.crates-io]` list from Rune's own `Cargo.toml` at the new
revision.

## Contributing

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall
be dual licensed under MIT or Apache-2.0, as in the [README](../README.md#license), without any additional terms or conditions.
