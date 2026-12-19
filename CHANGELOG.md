# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
What people using the app see of each version is in
[docs/USER_CHANGELOG.md](docs/USER_CHANGELOG.md), which the app shows as What's New.

## [Unreleased]

### Added

- The Windows viewer's **Game** button sends held keys and relative mouse motion for games. Press **F8** to return to desktop controls.
- Auto streaming preserves Best detail while adapting frame pacing and queued data to network and receiver load. An optional smoother motion setting allows extra compression while moving. Existing settings stay manual. Native-size H.264 sessions can send verified scroll updates and refine the picture in small lossless strips.
- The Windows viewer enlarges the latest picture on the GPU when available. Connection details include presentation timing and skipped frames. Hidden desktops slow down and audio can use a separate authenticated connection. These features negotiate support within protocol 15.

- A drag carries over from one of the other computer's monitors to the next, so a browser tab, a window, a file or selected text can be moved to another of its monitors while only one shows here. Hold the button and rest the pointer against the edge of the picture for 0.3 s where another monitor touches that one over there: the viewer shows that monitor (`ShowMonitor`) and the pointer comes in just inside its matching edge, at the same height (or column), with the button still down, as it would cross on the computer itself. Only where a monitor really touches that edge, so dragging a window to an outer edge still snaps it there; and not again for 0.7 s, while the new monitor's picture comes. The watcher asks for the monitors' places with `Watch { places: true }` and is sent them in a new `ScreenUpdate::Monitors` layout (kind 12, each monitor 13 bytes: size, main, and the top left corner on the desktop as two `i32`s), read again after every display mode change; watchers that don't ask get the old layout. Input that comes after a `ShowMonitor` waits (1 s at most) until that monitor shows, so the drag lands on it rather than on the one left. A computer on an older version sends no places, and the drag stays on its monitor. Protocol stays 15.
- The connection's stats can stay on the screen while another computer's screen shows, not only in the notch: a small pill of dark glass in the top right corner of the window, with the signal meter and the numbers ("4 ms · 18.4 Mbit/s · 60 fps"). It lets the pointer through, and fades almost away while the pointer is within 24 px of it, so what is under it can still be seen and clicked. The notch's new **Stats** button turns it on and off (shown while there is a connection to show), as do **Keep connection stats on their screen** under streaming quality and `otherdesk stats on|off`; the choice is kept in `settings.json` as `stream.overlay` (off by default) and applies to every computer's screen. It is this computer's own: the stream doesn't start again and the other computer isn't asked anything.

### Changed

- Two paired computers connected over the internet move to the local network as soon as they are on the same one again (a laptop back home, say), instead of staying on the internet until they disconnect. Each tries a computer it reaches over the internet on the local network when discovery sees it there (at once), and every 15 seconds where it listened when last connected on it; a connection there takes the place of the one over the internet on both computers, whichever dialed. A screen showing over the internet starts again on the local network, and drives open again over it. A computer reached straight at a public IPv6 address under the same /64 as one of this computer's says **Local network** rather than **Internet, direct over IPv6**: the router gives every computer on a network an address under the same prefix. Protocol stays 15.

## [0.3.3] - 2026-12-17

### Added

- How good the connection to each paired computer is, in words and in numbers. Each connected computer times its `Ping`s on the control connection (every 3 s, and once as soon as it connects): the round trip and how much it varies are smoothed (RFC 6298 style, a quarter each time), and a ping left unanswered longer than the usual round trip counts at once, so a stalled connection shows before its answer comes. The quality is the round trip plus twice the variation: under 30 ms **Excellent**, under 80 ms **Good**, under 160 ms **Fair**, otherwise **Poor**. Overview shows it beside **Connected** with four bars; **Screen & streaming** gets a **Connections** section with each computer's round trip and, while its screen shows, what the stream carries (Mbit/s, pictures a second, size and codec) and the round trip with the pictures queued, measured with a `Ping` on the screen stream once a second that the host answers with `ScreenUpdate::Pong` behind the pictures it already queued. The notch at the top of the screen shows the same at its bottom ("Excellent connection · 3 ms · 18.4 Mbit/s · 60 fps"), and `otherdesk list` says the round trip. A computer on an older version doesn't answer the stream's `Ping`, so its stream is timed on the control connection instead. Protocol stays 15.

## [0.3.2] - 2026-12-17

### Added

- Paired computers that never told each other how to be reached over the internet find each other there anyway, without sharing a local network again: two paired on 0.3.0 or older, say, and apart since. Each waits for the other at a meeting point, an iroh key both derive from the X25519 secret their device keys give them (no one else can work it out), on an endpoint of its own that only goes through the relay. The one that goes there shows a proof made from that secret for the iroh key it comes with, and the two say their iroh keys and relays as they would have once connected; then they connect as usual. A computer waits only for the paired computers it has no key for and that aren't connected, and goes to a meeting point at most every 20 seconds, when it has no key for a computer or that computer turns it away for not knowing its own. Both need this version, with the internet on through the same servers. Protocol stays 15.

## [0.3.1] - 2026-12-17

### Added

- The app turns the internet on. Under **This computer**, **Over the internet** chooses how paired computers on other networks are reached: **Off**, **Public servers** (number 0's) or **Your own relay**, with the relay's address typed the way people write it (`relay.example.com` is read as `https://relay.example.com`, by `otherdesk internet` too). A line below says when this computer is connected to them, or why not ("Not working: can't reach relay.example.com. It keeps trying."). Until now only `otherdesk internet` turned it on, so a computer set up with the app alone was never reached from another network.
- Overview says why a paired computer on another network isn't reached: the internet is off on this computer (**Turn on…** opens the setting), its servers can't be reached (**See why**), or, under the computer's name, the two haven't told each other how to be reached yet.

### Fixed

- Paired computers tell each other how to be reached over the internet every time they connect, whether or not the internet is on: `Internet` is sent with each connection and when the servers change, and no longer as `None`. Before, a computer said it only while its own internet was on, so two that paired first and turned it on after they parted never found each other. Computers paired on 0.3.0 or older connect on the same network once after both update. Protocol stays 15.
- A paired computer is also dialed at this computer's own relay, not only the one it last named, so two computers moved to a new relay while apart still meet.
- The internet's state follows the relay. It shows connected as soon as the relay takes this computer, where the app used to wait for something else to change; and when no relay answers for 10 seconds it says which server can't be reached, where it used to stay on "connecting".

## [0.3.0] - 2026-12-14

### Added

- The other computer's sound plays here while its screen shows: what plays on its speakers, captured with WASAPI loopback, sent as Opus (48 kHz stereo, 10 ms packets, 128 kbit/s) on the screen's own connection and played on this computer's default output. A small buffer (40 ms) keeps it in step with the picture: sound that falls behind is skipped rather than heard late, and nothing is sent while it is silent. The **Sound** button in the notch at the top of the screen turns it on and off; **Play their sound here** under streaming quality and `otherdesk hear on|off` do too, and `sound` in `stream` in settings.json keeps it. Sound stops while another desktop shows, and nothing is captured while nobody listens. **Let them hear this computer's sound** under screen sharing, or `otherdesk sound on|off` (`share_sound`), keeps this computer's sound to itself. Opus comes from `unsafe-libopus`, libopus translated to Rust, so nothing new to install to build it. A computer on an older version still shows and is shown, without sound: `Watch` asks for sound in a field older versions leave out, and only a computer that offers sound (`ScreenUpdate::Sound`) is sent `Sound` or `Audio`. Protocol stays 15.

### Changed

- The README is short, with a recording of switching to a paired computer's desktop and back. Using Otherdesk is in [docs/GUIDE.md](docs/GUIDE.md), building and releasing it in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).
- The `version-update` skill ships a release end to end: the release commit on a branch from `dev`, a pull request into `dev`, one from `dev` into `main` (merge commits only), then the setups built, tagged and published from this computer with `scripts/release.ps1`, and the release checked afterwards.

### Fixed

- `scripts/release.ps1` works on an ARM64 computer without clang on PATH: it finds Visual Studio's clang before its tests, as `scripts/installer.ps1` does for the ARM64 setup (both now share `scripts/clang.ps1`).

## [0.2.0] - 2026-12-08

### Added

- Paired computers reach each other over the internet, peer to peer with [iroh](https://iroh.computer) (QUIC, hole punching, a relay when that fails), with Otherdesk's own encryption on top. Pairing still happens on the local network; afterwards each tells the other how to reach it, and they reconnect over the internet when the network doesn't find them. Clipboard, files, drives and screens all work this way. Set the relay with `otherdesk internet URL` (or `n0` for n0's public servers, `off` to stop); `internet` in settings.json keeps it. Protocol 15.
- A connected computer shows how it is reached, in the app and in `otherdesk list`: on the local network, over the internet directly by IPv6 or IPv4 (through the NATs, hole punched), or through the relay. It changes as soon as iroh moves to a better path.
- A paired computer can be asked to update to the newest Otherdesk, also one on another version that can no longer connect: **Update it** in the app, or `otherdesk update N`. Paired computers on other versions now show in the app and in `otherdesk list`, with the version each one runs. The request (`Update`, answered by `Updating`) goes on a connection of its own, before any version check, and stays the same in every version; `Hello` now also carries the app's version. Only a paired computer can ask, and the setup comes only from the newest GitHub release, checked by its SHA-256. Where the Otherdesk service runs, its screen host updates silently, as SYSTEM, with no one at the computer: it closes the app, runs setup with `/VERYSILENT /HOME=…` for the same Otherdesk folder, and starts the app again for whoever is signed in. Without the service the app runs setup itself, and Windows asks the person there first. A computer on 0.1.0 doesn't know `Update` yet: update it there once.

### Changed

- Wake up says how it went: "Waking up…" until the computer connects, then "Didn't wake up" if it doesn't within two and a half minutes. Away from the network a computer was last on, Wake up isn't offered: the packets that wake a computer reach it only from its own network, never over the internet. It says so instead, and so do `otherdesk wake`, `otherdesk list` and a desktop showing a computer that isn't connected.

## [0.1.0] - 2026-12-08

### Added

- Computers running Otherdesk find each other on the local network and pair over an encrypted connection after both confirm the same 6-digit code. Paired computers reconnect on their own, also after the network drops.
- The clipboard is shared between paired computers: text, images, and files and folders of any size, sent when pasted, with an optional size limit.
- A virtual desktop can be bound to a paired computer: switching to it shows that computer's screen, full size, with the mouse and keyboard working on it. The notch at the top of the screen switches between its monitors and sends the shortcuts Windows keeps to itself.
- Screens stream with quality presets (Best, Balanced, Saver and Lossless), H.264, HEVC or AV1, HDR in its real colors, and can match the watching screen's shape.
- A paired computer's drives show in Explorer next to This PC, as disks, when WinFsp is installed and the other computer allows it.
- The Otherdesk service lets paired computers use a computer while it is locked, on the sign-in screen, on administrator prompts and with Ctrl+Alt+Del.
- Paired computers can be woken up over the network (Wake-on-LAN), from the app or with `otherdesk wake`.
- A Windows setup for each processor (x64 and ARM64) installs the app, the command line, the service and WinFsp, and updates an installed copy in place.
- The app checks GitHub for a newer release when it starts and every hour. An installed copy downloads the setup for its processor, checks its size and SHA-256, and offers Restart to update; any other copy offers Download.
- `scripts/release.ps1` publishes the version as a GitHub release from this computer, with both setups, their SHA-256 and that version's What's New as its notes.
- The app shows its version under This computer, and What's New shows what changed once after an update.

[Unreleased]: https://github.com/rodrigo2019/otherdesk/compare/v0.3.3...HEAD
[0.3.3]: https://github.com/rodrigo2019/otherdesk/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/rodrigo2019/otherdesk/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/rodrigo2019/otherdesk/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/rodrigo2019/otherdesk/releases/tag/v0.1.0
