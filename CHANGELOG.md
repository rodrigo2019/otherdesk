# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
What people using the app see of each version is in
[docs/USER_CHANGELOG.md](docs/USER_CHANGELOG.md), which the app shows as What's New.

## [Unreleased]

## [0.8.1] - 2026-12-25

### Added

- **Bring windows here**, in the tab at the top of the picture when the other computer has more than one monitor on: moves the windows on its other monitors, minimized and maximized ones too, to the one shown, such as a virtual display that starts empty.

### Fixed

- A second pointer no longer shows beside yours, trailing behind it. The other computer took moves that came while it waited for the next picture for someone else's and drew its pointer into the picture, all the time at a fixed frame rate.
- The same where Windows draws the pointer into the picture itself, such as with pointer trails on or on a monitor that can't show it apart: only that one shows.

## [0.8.0] - 2026-12-24

### Added

- **Resolution** has a third choice, **Virtual display** (`resolution virtual`): the other computer shows itself on a virtual monitor with this screen's exact size and refresh rate. **Their own monitors** (`monitors unchanged|secondary|off`) says what its monitors do meanwhile: stay as they are, stay on with the virtual one as the main one, or turn off. The virtual monitor waits up to 10 minutes for you to come back; except with **Unchanged**, less if someone uses that computer. It needs the Virtual Display Driver there, a new box in the x64 setup that starts unticked, and the Otherdesk service. Where it can't be used, the stream goes on as before and **Connections** says why. The virtual monitor goes also when the screen host or the service ends without turning it off.
- `otherdesk virtual-display install|uninstall|off|status`.
- Over the internet, Otherdesk goes through the proxy Windows is set to use (a setup script, automatic detection or a fixed one), asked again for each connection, so it follows a VPN that connects or disconnects. It signs in to the proxy with the Windows account (Negotiate or NTLM). Only the way to the relay and lookup servers goes through it; direct connections between computers don't. A proxy that turns it away isn't gone around, and the line under **Over the internet** says what it answered.

### Changed

- The relay's certificate may also come from an authority this Windows trusts, such as the company's whose proxy inspects HTTPS. What paired computers send each other stays encrypted end to end, inside.

### Fixed

- After a restart, Otherdesk reconnects by itself to a paired computer that automatic discovery doesn't see, such as across a VPN or between subnets, at the last local network addresses it kept for it. Before, someone had to connect by address again. These addresses are tried every 15 seconds at most. While Otherdesk can go over the internet, that is tried first, so old addresses don't hold it up.
- A computer connected over the internet is also tried at those addresses, and moves to the local network when it answers there.

## [0.7.0] - 2026-12-21

### Security

- Pairing has a new exchange, the one Bluetooth calls Numeric Comparison: before either screen shows the 6-digit code, each computer settles its part of it without knowing the other's. The code used to come from the encrypted handshake alone. A machine in the middle is left with one chance in a million for each pair of codes waiting at once.
- Pairing attempts no one confirms have to wait longer and longer, up to 5 minutes, all of them counted together, and at most 4 computers wait with a code at a time. Pairing started by the person at a computer isn't held up there, and paired computers never are.
- Unpairing a computer, or turning sharing off, ends its live stream, its input and any file it is still receiving, in the app and in the Otherdesk service. Before, it was checked only as each one started.
- The service downloads its updates to a folder only administrators can change, runs only the setup it checked, and its log folder is protected too.
- Computers that aren't paired can only take up a limited number of connections and little memory. Pictures and thumbnails that claim an impossible size are refused before memory is set aside for them.
- Another computer's drives can only be opened by the user who is running Otherdesk, not by other accounts on the same computer.

### Added

- **Pause screen and file sharing** in the tray icon's menu, which holds until you resume, also after a restart.
- The tray icon shows when someone sees this screen or has this computer's files open.
- **Open logs** and **Copy diagnostics** under **This computer**, and a log in the data folder.
- **Connect by address**, and what to check when a computer doesn't show up.
- Computers that couldn't be paired with say why: they didn't answer, it was cancelled there, their version is incompatible, or another computer has their address. Computers on the network with an incompatible Otherdesk are listed instead of hidden.
- While you watch a computer's screen, it and its monitors don't go to sleep by themselves.

### Changed

- The protocol is now 17. Both computers need this version to connect to each other; those already paired stay paired.
- Pairing requests are shown one at a time, and Escape cancels. A computer you just cancelled doesn't bring the window up again for a while.
- **Unpair** and **Update it** ask first, saying what they do.
- Opening Otherdesk while it runs in the tray shows its window instead of starting a second copy. `otherdesk run` refuses a data folder that is in use.
- When the watched monitor is unplugged or its lid closed, the main monitor shows instead. The watcher is told when no monitor is on, rather than that the screen is locked.
- With the service, another person's session isn't shown to your paired computers while they use the computer. The sign-in and lock screens still are.
- The host copies less memory for each picture when the viewer can't use scroll copies.
- Small text has more contrast, and Tab goes over a row of choices in one step.
- `scripts/release.ps1` publishes only setups built from the commit on `main` that it tags.

### Fixed

- Deleting a folder in another computer's drives no longer deletes what a junction or link inside it points to.
- Deleting something in another computer's drives that is in use, or that can't be deleted, gives an error instead of seeming to work.
- Deleting or changing a file in another computer's drives that was just renamed no longer affects a different file that took its old name.
- File operations reported as failed when the drives disconnected are no longer done afterwards.
- Files can no longer be saved by mistake on this computer in the folder of another computer that isn't connected.
- Another computer's drives come back by themselves after their connection is lost, taking them away no longer hangs while a file operation waits, and one disk that doesn't answer no longer holds up or disconnects the others.
- A folder in another computer's drives that can't be read completely, or with too much in it to show, gives an error instead of showing only part of it or disconnecting the drives. Folders no longer show old contents right after a change.
- A file whose name ends in a dot or a space is no longer mistaken for the one without it on a shared drive, and folders where other computers' drives are shown are left out of sharing however they are reached.
- Files that change after being copied, or while they are being pasted, give an error instead of arriving cut short or as a mix of the old and new contents. Copying them again works, and so does copying the same files after raising the size limit.
- A paste that waits for a slow or lost computer no longer blocks copying and pasting everything else, and a small picture file that unpacks to an enormous picture is turned down instead of using up memory.
- Accented capitals (Á, Ã, É) no longer garble the letters typed after them.
- AltGr characters come out on computers set to a layout without AltGr, such as US English, and text from text expanders, password managers and the emoji panel reaches the other computer.
- Ctrl, Shift or a mouse button no longer stays held on the other computer after a UAC prompt or on leaving its desktop.
- **Lossless** stays lossless. The host took a still Lossless picture for one its encoder was holding back and, after about six changes with a rest in between, switched to lossy video for the rest of the stream.
- At a fixed frame rate, the picture a scroll leaves is exact again. The first repeat after a scroll copy sent the whole picture as lossy video and dropped the strips that sharpen it.
- On a link so slow that one picture takes more than half a second, the detail of moving pictures drops as it should, and comes back when the link gets better. Input no longer stalls behind a picture being sent.
- After a stream restarts (another quality, or from the internet to the local network), the window keeps its input, monitor picker and sound button, **Match this screen** is applied again, and the other computer no longer refuses it for 5 s while it is still letting go of its screen.
- The picture, tab and stats fit the screen again after its resolution or scale changes, and after all of a computer's monitors were off, watching goes on with the same monitor.
- Sound from the other computer starts once an output device is there, when there was none as the stream began.
- Unpairing a computer while it is connecting no longer pairs it again, disconnects it even when that can't be saved, and reaches the other computer even while something big is still being sent to it. Cancelling works while the other computer is still being dialed.
- A paired computer that stops responding no longer holds up unpairing, pairing, settings or the clipboard for the other ones.
- "Updating…" ends after 10 minutes, or when the computer comes back on the old version, and says why.
- Updating no longer brings back, or removes, the service against what you chose in the app, and keeps it on your Otherdesk folder when another account's administrator password is used.
- If an update fails, the service and the app start again. Otherdesk stays open when you don't let an update make changes, two computers asking for an update at once start a single one, and a downloaded update that was deleted or quarantined is downloaded again.
- When Otherdesk can't start with Windows, its window opens and says why, with **Try again**. It also starts when it can't look for computers on the network, and keeps trying.
- An error no longer stays on every page until Otherdesk restarts, the window no longer freezes while something waits for the network or the disk, and quitting closes connections properly.
- Choosing **Your own relay** no longer turns the internet off until an address is applied.
- The file with this computer's key is written whole or not at all.
- Kernel memory no longer grows slowly while Otherdesk runs.

## [0.6.2] - 2026-12-21

### Added

- With `OTHERDESK_STREAM_TRACE` naming a file, the computer watching a screen writes a line for every picture (when it came, how long the network was waited on for it, its size, when the graphics chip had decoded it and when the window had drawn it), for every report the other computer sends about its own side, for the thumbnails and pointer shapes that come with the pictures, for what it asks of the other computer, and for every mouse button or key sent (without which one) and every tenth of a second the pointer moves. `scripts/stream-trace.py` lists the pictures after each press, to tell a picture that came late from one shown late, and the stretches in which pictures kept coming late, with what else went on in each.

### Changed

- A new ignored benchmark, `animation_on_a_link`, plays a window minimized and restored at a fixed 30, 60 and 90 fps after a still, sharpened screen, over localhost and through links of 1 Gbit/s, 300 Mbit/s and 100 Mbit/s, and reports the slots each animation loses. Its stand-in codec makes pictures of the sizes this computer's H.264 encoder makes, sharpening and repeats included. `MOTION_START_CODEC=encoder` uses this computer's encoder with a stand-in decoder, as a watcher on another computer would be, and the ignored `encoder_on_big_changes` test times the encoder at each motion quantizer and sizes repeats of a sharpened picture.

### Fixed

- At a fixed frame rate, a still screen's repeats are encoded at the motion quantizer instead of the sharp one: about 175 bytes each instead of about 60 KB at 1920×1080 (14 Mbit/s at 30 fps, 40 Mbit/s at 90), with the picture as sharp as before. A keyframe asked for on a still screen is still sharp.

## [0.6.1] - 2026-12-20

### Fixed

- A fixed **Frame rate (fps)** now holds its rate. The host waited for a new picture in the screen capture until the end of each slot, but DXGI's wait counts whole milliseconds on the system timer, which ticks every 15.6 ms unless a program raises it (and Windows 11 ignores that for programs out of sight), so with that tick a still screen got about 21 pictures a second at 30 fps. It now lets the capture wait only while a tick can't overrun the slot and looks every millisecond for the rest. A picture that came in the second half of a slot also skipped the next slot, as Auto does; at a fixed rate the next slot now starts where this one ends, and a late wake is made up in the next one. On this computer's own screen, 60 fps went from about 33 slots a second to 60 and 120 from about 64 to 120.

### Changed

- The `motion_start` benchmark's stand-in capture wakes on a timeout only at a 15.6 ms tick, as DXGI does, and the benchmark counts the pictures shown while the screen is still, which at a fixed rate must reach the same bar as in motion. The ignored `fixed_slots_on_this_screen` test counts a fixed rate's slots on this computer's screen.

## [0.6.0] - 2026-12-20

### Added

- **Frame rate (fps)** set to 30, 60, 90 or 120 is a fixed rate. The host sends that many pictures a second from the first one, encoding the still picture again in every slot while nothing changes, so motion starts at full rate. Flow control never lowers a fixed rate: a picture without credit or link budget is skipped, never queued, and pressure can still lower detail in **Motion** quality. With **Color detail** at **Auto**, a fixed rate favors one video stream, since two cost twice in every slot. Only **Auto** adapts the rate. The setting was **Frame rate limit (fps)**.

### Changed

- Auto's frame rate adaptation is the one from 0.5.0 again: flow control, the frame rate policy, capture pacing and the viewer's display pressure as they were in 0.5.0, without keeping the encoder awake after the picture stops changing. The encoder choice and recovery from 0.5.2 and the internet bridge without Nagle's delay stay.
- The `motion_start` benchmark plays each animation with the Smooth profile at Auto and at a fixed 120 fps; only the fixed rate has bars.

### Removed

- The `cadence` benchmark, which modeled the adaptation that 0.5.1 and 0.5.2 added.

## [0.5.2] - 2026-12-20

### Added

- A deterministic frame pacing benchmark, `cadence`, runs with the regular tests. It drives the sender's flow control and frame rate policy against a modeled host, link and 120 Hz viewer, and fails when a scenario falls below its bar for frames shown, worst gap, or typical or worst delay from the host's screen to the viewer's. Each scenario runs eight times with different random delays and display phases.
- An ignored benchmark, `motion_start`, plays animations after a still second through the real pipeline on one computer: two paired nodes on localhost, the real sender, transport, frame rate policy and viewer, with stand-in hardware codecs (which have bars) or this computer's own. Every picture is numbered, so it measures frames shown, gaps and delay per animation. `encoder_after_stillness` times the encoder alone after a still second, and `encoder_at_each_rate` at 120, 90 and 60 pictures a second.

### Changed

- Streaming above 60 fps starts sooner. Six frames within budget on hardware encoding and decoding lift the rate instead of twelve, and an occasional slow frame takes back part of that progress instead of all of it.
- Slow frames in the first 200 ms of motion after a still screen no longer lower the frame rate. Fewer than six slow encodes or decodes in a row no longer lower it either; a busy display or a congested link still does after three.
- After the frame rate drops, 300 ms of headroom brings it back to the highest rate the measured encode and decode times fit, instead of one step every 1.2 s. Display and network limits are tried again after 300 ms, waiting up to 2.4 s while each try fails.
- For 3 s after the screen last changed, a hardware encoder gets the still picture again every 100 ms, so GPU clocks at both ends stay up for the next motion. Only on a link with a round trip of 4 ms or less that moves those pictures in a couple of milliseconds, so they never hold back the first moving one. On a hardware codec this brings the first moving picture from about 30 ms to about 10 ms after the motion starts, and removes the 20 to 35 ms gap that followed it.
- Still pictures that both ends encode and decode in hardware within the budget now count towards 90 and 120 fps, so motion starts at the fastest allowed rate instead of 60. Eight slow moving frames in a row still lower the rate, and after that, or after three slow moving frames in a row, still pictures don't raise it again for 10 s.
- Hardware video encoders no longer make a keyframe every 10 seconds unasked. On a screen of text one is over a megabyte and held motion for about 100 ms; viewers still ask for one whenever they need it. An encoder that refuses so long an interval keeps one every 10 seconds.

### Fixed

- When choosing a video encoder, a hardware encoder that works now always comes before software. Software used to win whenever it encoded the flat test picture faster, and a GPU at rest takes 70 to 115 ms a picture in the quarter of a second the test gives it, where it takes about 7 ms once streaming; on a screen of text the software encoder is several times slower, and a stream that chose it stayed at 40 to 60 fps for up to five minutes. When neither hardware encoder answers in time, they are tested once more before software is chosen.
- A hardware video encoder that holds a picture back for 250 ms is now replaced by a new hardware session, and moves on to the next slower kind only if that happens again within a minute. It used to go straight to the software encoder, and to keep that choice for five minutes, after a single hold-up from the driver.
- Encode times in the first 250 ms of motion after a pause no longer count as evidence for trying the software encoder: the hardware encoder's clocks are still coming up.
- Over the internet, screen replies (acknowledgements and input) to the host are no longer held back by Nagle's algorithm on the local bridge.

## [0.5.1] - 2026-12-20

### Fixed

- Screen streaming no longer combines slow frames or discarded pictures from before a pause with new feedback to lower the frame rate when motion resumes.
- The capture scheduler no longer skips the next frame when copying a new picture takes more than half a frame interval but still finishes on time.

## [0.5.0] - 2026-12-20

### Added

- **Screen & streaming** offers four video profiles: **Automatic**, **Productivity**, **Smooth** and **Gaming**. Selecting one sets quality and delay without overriding explicit frame rate, color, acceleration, codec or resolution preferences. **Gaming** leaves the viewer's **Game** input controls separate.
- **Advanced** adds frame rate limits (Auto, 30, 60, 90 or 120 fps), color detail (Auto, 4:4:4 or 4:2:0) and a software video option for troubleshooting. The `otherdesk run` commands are `profile`, `fps`, `chroma` and `acceleration`.
- **Connections** → **Details** and the `diagnostics` command show the active format, encoder and decoder, target and presented frame rates, reported limits and fallbacks. The app also breaks down host and viewer timings, frame intervals and input waits.
- Windows can use Direct3D 11 textures for capture, color conversion, Media Foundation video and presentation on supported configurations. Otherdesk checks processing time and buffered frames when evaluating video encoders. CPU paths remain available.
- New opt-in tests model frame pacing under load and measure framed traffic with reverse input over TCP loopback.

### Changed

- **Update both computers.** Protocol 16 replaces protocol 15. The viewer sends stream preferences and decoder feedback, and the host reports its active limits and timings. Computers on different protocols cannot connect for normal sharing.
- Frame pacing accounts for both displays' refresh rates and measured processing times. Rates above 60 fps require hardware encoding and decoding that can keep up. Missed capture slots expire instead of triggering a burst of pictures.
- Existing quality settings are preserved. **Motion** under **Advanced** replaces **Auto** with **Prefer smoother motion** enabled.

## [0.4.0] - 2026-12-19

### Added

- The Windows viewer's **Game** button sends physical key presses and releases and relative mouse movement. The viewer combines consecutive mouse movements waiting for the network, preserving the order of clicks and keys. F8, focus loss, a desktop switch or a disconnect releases the controls.
- **Auto** keeps the detail of **Best (LAN)** and adjusts frame pacing and the amount of data in flight to reduce delay. New installations use Auto. Existing quality choices stay in place. **Prefer smoother motion** allows extra compression while the picture changes.
- Native-size H.264 streams can reuse verified regions when scrolling and refine still pictures in lossless strips. The Windows viewer can enlarge the picture on the GPU.
- The **Stats** button pins connection quality, round-trip time, throughput and frame rate over the remote desktop. The panel lets clicks through and fades near the pointer. Connection details include presentation timing and skipped frames.
- Holding a drag at a shared monitor edge for 0.3 seconds moves it to the neighboring remote monitor. The viewer keeps the button down until the drag ends.

### Changed

- Hidden desktops slow down to at most two frames per second and pause still-picture refinements. Audio can use a separate authenticated connection. Both computers negotiate these capabilities within protocol 15.
- Paired computers switch from the internet to the local network when they discover each other there again. Screen sharing and drives reconnect over the local route. Direct IPv6 connections within the same /64 appear as **Local network**.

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

[Unreleased]: https://github.com/rodrigo2019/otherdesk/compare/v0.8.1...HEAD
[0.8.1]: https://github.com/rodrigo2019/otherdesk/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.6.2...v0.7.0
[0.6.2]: https://github.com/rodrigo2019/otherdesk/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/rodrigo2019/otherdesk/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/rodrigo2019/otherdesk/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/rodrigo2019/otherdesk/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.3.3...v0.4.0
[0.3.3]: https://github.com/rodrigo2019/otherdesk/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/rodrigo2019/otherdesk/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/rodrigo2019/otherdesk/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/rodrigo2019/otherdesk/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/rodrigo2019/otherdesk/releases/tag/v0.1.0
