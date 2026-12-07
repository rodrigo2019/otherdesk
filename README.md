<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/otherdesk-logo-dark.svg">
    <img src="assets/brand/otherdesk-logo.svg" alt="Otherdesk" height="56">
  </picture>
</h1>

**Turn a virtual desktop into another computer.**

Create a new virtual desktop, bind it to a second machine on your network, and
switching to that desktop (`Ctrl+Win+→` on Windows) hands your mouse, keyboard
and clipboard to that machine. Switch back and you are on your own computer
again. No extra window, no remote screen: the other computer's own monitor
shows it, and your desktop switcher becomes the KVM.

> **Status: early development.** Computers running Otherdesk find each other
> on the local network, pair over an encrypted connection and share the
> clipboard: text, images, files and folders. Input and desktop switching are
> not implemented yet.
> See the [roadmap](#roadmap).

## Try it

You need [rustup](https://rustup.rs); it installs the Rust version this repo pins
(1.99.1, the same as Rune's) the first time you build. On Windows, also the
Visual Studio C++ build tools rustup asks for.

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

## Roadmap

- [x] Peer protocol: framed messages, handshake with protocol version
- [x] Encrypted connections and pairing with a code
- [x] Find computers on the local network automatically
- [ ] Tray app and settings (started: tray icon, computers found and paired)
- [x] Shared clipboard: text and images (Windows)
- [x] Shared clipboard: files and folders of any size, sent when pasted, with an optional size limit (Windows)
- [ ] Trust computers signed in to the same Microsoft account without a code
- [ ] Windows: detect virtual desktop switches
- [ ] Bind a virtual desktop to a peer
- [ ] Capture mouse and keyboard while a bound desktop is active, replay them on the peer
- [ ] Linux and macOS

## How it is built

| Crate | What it does |
|---|---|
| [`otherdesk-app`](crates/otherdesk-app) | Tray icon and settings window, built with [Rune](https://github.com/anomalyco/rune) |
| [`otherdesk`](crates/otherdesk) | The same without a window: `otherdesk run` |
| [`otherdesk-core`](crates/otherdesk-core) | The engine: identity, encrypted connections, discovery, pairing, clipboard sharing |
| [`otherdesk-proto`](crates/otherdesk-proto) | Messages peers exchange, and how they are framed on the wire |
| [`otherdesk-platform`](crates/otherdesk-platform) | What Otherdesk needs from the OS: clipboard (done for Windows), input, virtual desktops |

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
