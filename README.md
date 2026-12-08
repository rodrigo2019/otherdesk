<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/otherdesk-logo-dark.svg">
    <img src="assets/brand/otherdesk-logo.svg" alt="Otherdesk" height="56">
  </picture>
</h1>

**Turn a virtual desktop into another computer.**

Create a new virtual desktop, bind it to a second machine on your network, and
switching to that desktop (`Ctrl+Win+→` on Windows) shows that machine's
screen, full size, and will hand it your mouse and keyboard. Switch back and
you are on your own computer again: your desktop switcher becomes the KVM, and
the clipboard is shared between them.

> **Status: early development.** Computers running Otherdesk find each other
> on the local network, pair over an encrypted connection, share the
> clipboard (text, images, files and folders) and show a paired computer's
> screen on a virtual desktop, with your mouse and keyboard working on it.
> See the [roadmap](#roadmap).

## Install

On Windows, run the setup for the computer's processor on each computer:
`Otherdesk-<version>-x64-setup.exe` for Intel and AMD,
`Otherdesk-<version>-arm64-setup.exe` for ARM (Snapdragon); each refuses the
other kind. It asks for administrator once and installs, each a box you can
untick:

- **Otherdesk** in Program Files, in a Start menu folder with its uninstaller,
  through the firewall, and `otherdesk` on PATH for the command line;
- **the Otherdesk service**, so paired computers can use this one locked, on
  the sign-in screen and on administrator prompts (see
  [the service](#locked-signing-in-uac-prompts-the-service));
- **starting with Windows**, in the tray;
- **[WinFsp](https://winfsp.dev)**, for other computers' files in Explorer,
  offered only where it isn't installed yet.

Running a newer setup updates it in place, service included. Uninstalling
(from the Start menu folder, or Settings → Apps) removes it and the service, leaving your identity and paired
computers in `%APPDATA%\Otherdesk`.

### Updates

The app looks for a newer release on GitHub when it starts and every hour
after that (**Check now** under *This computer* → *Updates* asks at once).
An installed copy downloads the new setup by itself, checks its size and
SHA-256 against GitHub's, and then offers **Restart to update**: Windows asks
to let setup make changes, setup runs with its progress showing and the
choices made last time, and Otherdesk starts again. **Not now** hides that
version until a newer one comes out. A copy that isn't the installed one
(`cargo run`, a copy elsewhere) offers **Download** instead, which opens the
release page.

The setup isn't signed yet, so Windows shows it as from an unknown publisher.

### Building the setup

Building the setup needs [Inno Setup](https://jrsoftware.org/isdl.php) 6.6 or
later:

```powershell
.\scripts\installer.ps1
```

It builds both setups, each for its own processor whatever this computer's is
(`-Architecture x64` or `arm64` for one), downloads WinFsp's installer once into
`installer\deps` (checked against a pinned SHA-256) and writes the setups to
`dist\installer`. `installer\art\generate.py` draws the wizard's images.

### Releasing

Raise `version` under `[workspace.package]` in the root `Cargo.toml`, write its
notes, commit to `main`, then, from a clean checkout of that commit:

```powershell
.\scripts\release.ps1
```

[`scripts/release.ps1`](scripts/release.ps1) runs on this computer, not in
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
changed is in [CHANGELOG.md](CHANGELOG.md) for developers and in
[docs/USER_CHANGELOG.md](docs/USER_CHANGELOG.md) for people using it, which
the app shows as **What's new** once after an update and on GitHub as the
release's notes. [.claude/skills/version-update](.claude/skills/version-update/SKILL.md)
is how to make a version, up to publishing it.

## Try it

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

## How computers trust each other

Each computer makes a key pair the first time it runs (in
`%APPDATA%\Otherdesk` on Windows); the public key is its ID. Connections use
the [Noise](https://noiseprotocol.org) XX handshake, so everything after it is
encrypted and both sides know which key they are talking to. Pairing compares a
code derived from that handshake: a machine in the middle would produce a
different code on each screen. Paired IDs are kept in `paired.json`; anything
else that connects has to be paired before it can do anything.

## The shared clipboard

When you copy text or an image, Otherdesk sends it to every paired computer
that is connected, so it is already there when you press `Ctrl+V` on the other
keyboard. Images travel as PNG, up to 64 MiB. Only what you copy while
computers are connected is sent, never what was on the clipboard before, and
nothing goes to a computer that isn't paired.

Files and folders copied in Explorer work like Remote Desktop's: only their
names and sizes are sent when you copy. Pasting asks the computer they came
from for each file over its own encrypted connection, and Explorer writes it
as it arrives, with its usual progress window, so there is no size limit and
nothing is transferred for a copy you never paste. The files must still be
there, and that computer still connected, when you paste. Names Windows can't
store are changed, and nothing can land outside the folder you paste in.

The **Clipboard** section of the window turns files off or sets the largest
copy of files to send or accept (CLI: `files on|off`, `limit 2GB|none`). Each
computer's settings cover what it sends and what it accepts, in
`settings.json` next to `paired.json`. With `OTHERDESK_TRACE` set to a file
path, Otherdesk logs there what Explorer asks for while pasting.

## Another computer's screen on a virtual desktop

In the **Screen** section of Otherdesk's window, press **Make a desktop** next
to a paired computer: Otherdesk adds a virtual desktop named after it, and
**Remove desktop** takes it away again. Windows has no public API for that, so
Otherdesk uses Explorer's internal one, whose layout we read from the
marshaling proxy Windows ships for it (`actxprxy.dll`); it is known for
Windows 11 23H2 and 24H2 and later. On other versions, make a desktop with
`Ctrl+Win+D`, name it in Task View (`Win+Tab`), and pick which computer it
shows in the same section. From then on that desktop holds a
full-screen window with the other computer's screen, live; it streams while
the desktop shows and for 30 seconds after you switch away, so switching back
is instant. The video is made by the graphics card when it can, and
travels over the same encrypted connections as everything else. A screen
bigger than the one showing it is sent at that screen's size (a 2880×1800
notebook as 1728×1080 on a Full HD screen), since more pixels only add
delay. At most two pictures are on their way at once (one to three, see
below): when the network or the other computer falls behind, pictures are
skipped rather than showing ever later.

On that desktop your mouse and keyboard work the other computer: the
pointer goes where it points in the picture, and what you type comes out
as on your keyboard: text is made with this computer's layout (accents,
AltGr and all) and arrives as characters, so a Brazilian ABNT2 keyboard
types `ç` and `á` on a computer set to US English, whose own keyboard keeps
its layout. Shortcuts (with Ctrl, Alt or Win) and keys that type nothing
(Enter, arrows, F1…) travel as physical keys. While the
window is in front it takes every key, so no shortcut acts here: Alt+Tab,
the Windows key and the rest all go to the other computer. The way out is
switching desktops, with `Ctrl+Win+←/→` or a four-finger swipe on the
touchpad, and leaving lets go of every key and button on the other side.
Only `Win+L`, `Ctrl+Shift+Esc` and `Ctrl+Alt+Del` are kept by Windows for
itself: the tab at the top of the window has a button for each (see below).
The pointer over the picture is
your own, with the shape the other computer's has (arrow, text, hand,
resize…), so it moves without the video's delay; the real one is left out
of the picture while it is where you put it, and shows in it when someone
moves it over there or a program gives it a shape of its own. Windows
doesn't let this reach the other computer's lock screen, UAC prompts or
programs running as administrator (Task Manager among them) unless the
Otherdesk service is installed there (see below).

The main monitor of the other computer shows first. When it has more than
one, a small tab sits at the top middle of the window: point at it and it
opens into a button for each monitor (its number and size, a star on the
main one); click one to see it instead. The pointer and clicks then land on
that monitor. The same tab, shown whenever your mouse and keyboard
work the other computer, has a button for each shortcut Windows keeps here:
Lock (`Win+L`), Task Manager (`Ctrl+Shift+Esc`) and, with the service,
Security (`Ctrl+Alt+Del`).

Each computer decides whether paired computers may see its screen (the switch
at the top of the Screen section; CLI: `screen on|off`) and shows who is
watching. CLI: `desktops` lists the desktops,
`desktop new 1` makes one for computer 1, `desktop 2 1` makes desktop 2 show
computer 1, `desktop 2 none` undoes it and `desktop 2 remove` removes it.

### Locked, signing in, UAC prompts: the service

Windows keeps the lock and sign-in screens, UAC prompts and programs run as
administrator away from ordinary programs. To reach them, install the
Otherdesk service on the computer whose screen is shown: **Install** under
"Also on the lock screen and UAC prompts" in the Screen section, or, in a
terminal run as administrator:

```powershell
otherdesk service install
```

Windows asks once. The setup installs it too, unless its box is unticked.
The service starts with Windows and keeps a *screen host*
running as SYSTEM on the computer's own screen (port 47481, opened in the
firewall), which follows it onto the lock screen and UAC prompts; the
other computer uses it whenever it answers, and the app otherwise. With it:

- the screen shows on the sign-in screen after a restart, before anyone signs in;
- you can type the password, unlock, and answer UAC prompts;
- the tab at the top of the window gains **Ctrl+Alt+Del**, and Task Manager
  opens as administrator and can be used.

`otherdesk service status` says whether it runs; `otherdesk service
uninstall` removes it. It runs a copy of `otherdesk.exe` in
`C:\Program Files\Otherdesk`, so install it again after updating
Otherdesk. What it does is written to `C:\ProgramData\Otherdesk\service.log`
and `screen-host.log`. Ctrl+Alt+Del needs the "software Ctrl+Alt+Del"
policy, which installing turns on (and removing turns off again, if it did).

### Waking a computer up

A paired computer that's off or asleep can be woken over the network
(Wake-on-LAN): **Wake up** next to it under Paired computers, `wake N` in
`otherdesk run`, or `otherdesk wake NAME`. Opening its desktop also wakes it,
and shows its screen when it's back. Each computer tells the computers
paired with it how to wake it (its network cards' addresses) when they
connect, so it must have connected once with this version first. It must
also allow it:

- in its BIOS/UEFI, "Wake on LAN" (or "Power on by PCI-E") on;
- in Device Manager, its network card's Power Management: "Allow this device
  to wake the computer" and "Only allow a magic packet"; under Advanced,
  "Wake on Magic Packet" on;
- for waking from off rather than asleep: Fast Startup off (Control Panel,
  Power Options, "Choose what the power buttons do");
- a cable: most Wi-Fi cards can't be woken.

The packets go to the whole local network, so both computers must be on the
same one.

### How sharp, how fast

The **Streaming other screens here** section sets how the screens this
computer shows are sent to it; the computer showing its screen does as
asked, and a change takes effect at once.

| Quality | For | Pictures a second | While text scrolls | When the screen stops |
|---|---|---|---|---|
| **Best (LAN)** (default) | a wired local network | 60 | about 50 Mbit/s | the same as the screen to the eye |
| **Balanced** | Wi-Fi | 60 | about 20 Mbit/s | the same as the screen to the eye |
| **Data saver** | a VPN or the internet | 30 | a few Mbit/s | sharp text, after a moment |
| **Lossless** | a wired gigabit network | 60 | about 280 Mbit/s | exactly the screen, always |

**Lossless** sends no video at all: the screen is cut into 64×64 squares,
only the squares that changed are sent, every pixel exactly, compressed
with [zstd](https://facebook.github.io/zstd/) in as many parts as the
processor has threads. A word typed costs a few KB; a whole 1920×1200 screen
of text scrolling about 560 KB a picture (16 times smaller than the pixels
themselves), 3 ms to pack and 3 ms to unpack. If the network can't keep up,
pictures are skipped, never blurred.

What makes it sharp:

- **Every pixel's own color (4:4:4).** Video normally keeps color at half
  resolution (4:2:0), which smears the colored edges ClearType draws around
  text. Otherdesk sends two ordinary 4:2:0 videos at once: the first holds
  the brightness of every pixel and the color of every other one, the second
  the color of the rest. Any H.264, HEVC or AV1 encoder and decoder can make
  and show them; where the graphics card can't run two encoders at once,
  the stream falls back to 4:2:0.
- **A fixed quantizer instead of a fixed bitrate.** Each preset keeps detail
  at one level however much it costs, rather than blurring whatever doesn't
  fit a budget.
- **Still pictures refined.** When the screen stops changing, three more
  pictures go at a much finer quantizer, so text left on screen ends up as
  sharp as the original.
- **Shrinking by area.** A screen sent smaller is resampled with each
  pixel's exact coverage (BT.709 color throughout) instead of averaging
  whole blocks of pixels.
- **Enlarging sharply.** A screen smaller than the one showing it (a Full
  HD desktop on a 2880×1800 notebook) is made bigger by Otherdesk with a
  Catmull-Rom filter, to exactly the size it shows at, instead of being
  left to Windows' bilinear stretch, which blurs text. It can't add detail
  the smaller screen doesn't have: text there is drawn with fewer pixels.
- **The other computer's resolution matched to this screen.** While its
  screen shows here, the other computer switches its monitor to a display
  mode of its own with this screen's shape (16:9, 16:10…), or the nearest
  it has, and of those the one nearest the size it had: a 1920×1080
  monitor watched on a 16:10 screen runs at 1680×1050, a 2880×1800
  notebook watched on a 16:9 one at 2560×1440. The picture then fills this
  screen with no black bars, and the desktop keeps about its size, so the
  scale set in Windows still suits it. It never goes more than 30% smaller
  or bigger than the mode it had (with nothing of a better shape in that
  range it stays as it is), the change is never saved, and its own mode
  comes back when the stream ends (or if Otherdesk quits, or the computer
  restarts). **Resolution** in the same section
  turns it off (CLI: `resolution match|keep`).
- **HDR shown right.** A monitor in HDR is captured as Windows composes it,
  in 16-bit floating point, and brought back to ordinary colors using the
  SDR content brightness set in its display settings: windows look the
  same as they do there, not washed out. Things brighter than that (HDR
  video, games) are clipped to white.

Measured on a 2880×1800 screen of text sent at 1728×1080 (Snapdragon X
encoder, Microsoft's software decoder), against the screen shrunk exactly;
PSNR in dB over every pixel / over the edges of text, higher is better
(above 45 dB the difference can't be seen). The two videos of 4:4:4 are
encoded and decoded side by side:

| | Moving (text scrolling) | Still | Data while moving | Encode + decode a picture |
|---|---|---|---|---|
| Before (4:2:0, 13 Mbit/s, block averaging) | 25.1 / 15.3 | 25.0 / 15.2 | 13 Mbit/s | 8.6 + 6.1 ms |
| Data saver | 35.4 / 26.9 | 43.7 / 36.7 | 4 Mbit/s (30 a second) | 8.9 + 7.5 ms |
| Balanced | 39.7 / 31.7 | 48.3 / 42.9 | 21 Mbit/s | 9.3 + 7.8 ms |
| Best (LAN) | 44.4 / 37.5 | 51.1 / 47.0 | 47 Mbit/s | 9.8 + 9.1 ms |

**Delay** (CLI: `delay 1|2|3`) is how many pictures may be on their way at
once: **Lowest** shows each one as soon as possible but stutters if the
network or decoder lags, **Smoothest** lets two wait. **Codec** (CLI:
`codec auto|h264|hevc|av1`) is H.264 unless you pick another: HEVC needs
less data but Microsoft's decoder holds each picture back by one, AV1 needs
the least but encodes slower; a codec either computer lacks falls back to
H.264. CLI: `quality best|balanced|saver|lossless`.

The two computers must run the same protocol version of Otherdesk (protocol 15).

## Another computer's files in Explorer

A paired computer can show up in Explorer's navigation pane, named after it,
at the same level as **This PC**, the way OneDrive does. Inside are its
drives as disks, with their names and a disk's icon (`OS (C:)`, `Data (D:)`…),
and you can open, copy, change, rename and delete anything there, as the
person signed in on that computer could.

The entry stays for as long as the two computers are paired, empty while the
other one isn't connected, and goes when you unpair them. Explorer reads its
navigation pane when it starts, so a computer you just paired shows there
from the next time Explorer starts (signing out and in, or restarting
Explorer); until then, **Open** in the Files section opens it all the same.
The files are in `%LOCALAPPDATA%\Otherdesk\Computers\<name>`. If that folder
can't be used, the computer shows in **This PC** as a drive letter instead
(`Z:`, counting down).

That is a lot to hand over, so each computer decides: it is off until you
turn on **Let paired computers open this computer's files** in the **Files**
section on the computer whose files they are (CLI: `drives on|off`). Turning
it off takes its files away from the others at once. The Files section shows
which computers have yours open, and next to each connected computer, where
its files are here (**Open** shows them in Explorer; CLI: `open N`).

Showing the drive needs [WinFsp](https://winfsp.dev), a free driver that lets
programs add drives to Windows (the setup installs it), on the computer that *looks*; the
computer whose files they are needs nothing extra. Without WinFsp, Otherdesk
says so in the Files section and works as before. Files travel over the same
encrypted connection as everything else, read and written as you use them, so
nothing is copied ahead of time.

## Roadmap

- [x] Peer protocol: framed messages, handshake with protocol version
- [x] Encrypted connections and pairing with a code
- [x] Find computers on the local network automatically
- [ ] Tray app and settings (started: tray icon, computers found and paired)
- [x] Shared clipboard: text and images (Windows)
- [x] Shared clipboard: files and folders of any size, sent when pasted, with an optional size limit (Windows)
- [ ] Trust computers signed in to the same Microsoft account without a code
- [x] Windows: detect virtual desktop switches
- [x] Bind a virtual desktop to a peer
- [x] Show the peer's screen on its desktop (Windows)
- [x] Mouse and keyboard on the peer's screen (Windows)
- [x] Pick which of the other computer's monitors to see
- [x] The other computer's files in Explorer, next to This PC, its drives as disks (Windows, with WinFsp)
- [ ] Adapt video quality to the network
- [x] The lock and sign-in screens, UAC prompts and Ctrl+Alt+Del, with a Windows service
- [x] Wake a paired computer over the network (Wake-on-LAN)
- [ ] Sound
- [ ] Linux and macOS

## How it is built

| Crate | What it does |
|---|---|
| [`otherdesk-app`](crates/otherdesk-app) | Tray icon and settings window, built with [Rune](https://github.com/anomalyco/rune) |
| [`otherdesk`](crates/otherdesk) | The same without a window: `otherdesk run` |
| [`otherdesk-core`](crates/otherdesk-core) | The engine: identity, encrypted connections, discovery, pairing, clipboard, screen and file sharing |
| [`otherdesk-proto`](crates/otherdesk-proto) | Messages peers exchange, and how they are framed on the wire |
| [`otherdesk-update`](crates/otherdesk-update) | Updates from GitHub releases: the newest one, its setup downloaded and checked, and the hand-off to it |
| [`otherdesk-platform`](crates/otherdesk-platform) | What Otherdesk needs from the OS: clipboard, screen capture and video, virtual desktops, drives (done for Windows), input |

Only `otherdesk-app` depends on Rune. Rune is pre-release and pinned to one
revision in the root `Cargo.toml`; to bump it, change that revision everywhere
and copy the `[patch.crates-io]` list from Rune's own `Cargo.toml` at the new
revision.

## Related projects

Otherdesk stands on ideas from
[Deskflow](https://github.com/deskflow/deskflow),
[Input Leap](https://github.com/input-leap/input-leap),
[lan-mouse](https://github.com/feschber/lan-mouse) and Microsoft's
Mouse Without Borders, which share a mouse and keyboard by moving the pointer
past the edge of the screen. Otherdesk instead ties each computer to a
virtual desktop, so you move between machines the way you already move between
desktops.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.
