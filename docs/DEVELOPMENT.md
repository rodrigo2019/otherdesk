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
full-screen scroll. Off, Detail and Motion correspond to Best, Auto and
Auto with **Prefer smoother motion** enabled.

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
