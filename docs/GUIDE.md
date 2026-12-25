# Otherdesk guide

Everything Otherdesk does, in detail. The [README](../README.md) is the short
version; building and releasing are in [DEVELOPMENT.md](DEVELOPMENT.md).

## Installing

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
- **the virtual display driver** (x64 only, unticked at first), to show this
  computer at the exact size of the screen it is watched on (see
  [Virtual display](#virtual-display));
- **starting with Windows**, in the tray;
- **[WinFsp](https://winfsp.dev)**, for other computers' files in Explorer,
  offered only where it isn't installed yet.

Running a newer setup updates it in place, service included. Uninstalling
(from the Start menu folder, or Settings → Apps) removes it and the service, leaving your identity and paired
computers in `%APPDATA%\Otherdesk`.

### Updates

**Update both computers to 0.7.0.** It uses protocol 17. A computer still
on protocol 16 (including 0.6.2) can't connect for sharing. If **Update it**
appears under **Paired computers**, you can ask the other computer to update
even when the protocols differ. Otherwise, run the new setup there too.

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

### One Otherdesk at a time

Closing the window leaves Otherdesk in the tray, and opening it again shows
that window rather than starting a second copy. The app and `otherdesk run`
can't use the same data folder at once either: whichever starts second says
so. An Otherdesk started as administrator isn't found by one opened normally,
which then says that another copy is running: quit the first from its own tray
icon. To run a second copy on purpose, give it a folder of its own with the
`OTHERDESK_HOME` environment variable.

### Pausing

**Pause screen and file sharing** in the tray icon's menu stops showing this
computer's screen, sharing copied files and opening its files to others, all at
once. **Resume** (there, or in the window) gives back just what was on before,
also after a restart. Copied text and images can't be paused: they still go to
connected computers. If pausing or resuming fails, the window opens and says
what is shared.

The tray icon gets an amber dot while someone sees this screen or has this
computer's files open, and its tooltip and menu say who.

### If something goes wrong

When Otherdesk can't start, its window opens and says why, with **Try again**,
also when it was starting with Windows in the tray. What it did and what
failed is kept in `logs` in its data folder, two files of at most 1 MB:
**Open logs** under *This computer* shows them. They never hold what you copy
or type, pairing codes or keys. **Copy diagnostics** copies the version, the
settings, how each computer is connected and the last log lines, to paste
where you ask for help. Computers' names, addresses, relay and ids are taken
out, but read it before you send it.

## How computers trust each other

Each computer makes a key pair the first time it runs (in
`%APPDATA%\Otherdesk` on Windows); the public key is its ID. Connections use
the [Noise](https://noiseprotocol.org) XX handshake, so everything after it is
encrypted and both sides know which key they are talking to.

Pairing compares a 6-digit code. Before either screen shows it, the two
computers exchange random numbers, new ones each time: the computer that was
connected to first commits to its number (it sends a hash of it), then the other
one sends its own, and only then is the first number revealed and checked. The
code is drawn from the handshake and both numbers. If anything doesn't check
out, the connection ends and no code is shown. This is the exchange Bluetooth
uses for the same purpose (*Numeric Comparison*, in the
[Bluetooth Core Specification](https://www.bluetooth.com/wp-content/uploads/Files/Specification/HTML/Core-54/out/en/host/security-manager-specification.html),
Vol 3, Part H, 2.3.5.6.2).

A machine in the middle would have a different handshake with each computer, and
can't choose a code: every number is settled before the others are known. It can
only begin again and hope for two that match, which has one chance in a million
for each new code and each one waiting on the other computer. So those are kept
few:

- Computers that aren't paired can begin 11 times in the first 9 minutes or so,
  then once every 5 minutes, all of them together. It starts over once you
  confirm a pairing, or after an hour without attempts.
- At most 4 of them wait with a code at a time.

Even two codes that match do nothing until someone confirms them on both
computers. If you didn't ask to pair, don't confirm.

When others keep trying, a computer you pair from may be told to try again
later. Starting the pairing on the other one, or on both, works right away. And
computers already paired are never held up.

Paired IDs are kept in `paired.json`; anything else that connects has to be
paired before it can do anything. Computers paired by an older Otherdesk stay
paired: only new pairings go through this. Both computers have to speak
protocol 17 to connect to each other.

A computer asking to pair opens the window with its code. Only one is shown at
a time: others wait until that one is confirmed or cancelled, so the code you
are comparing never changes under you. One you just cancelled can ask again,
but for five minutes that is only a line on the Overview, with **Show code**.
Escape cancels. When pairing fails, the computer's row says why.

**Unpair** and **Update it** ask first, saying what they do: unpairing makes
both computers forget each other (one that isn't connected finds out the next
time it tries), and updating can close Otherdesk there for a minute or two.

### When a computer doesn't show up

After ten seconds without finding any computer, the Overview lists what to
check: that Otherdesk is running there, that both are on the same network,
that no firewall is in the way and that both have the same version. With
others around, **What to check** opens the same list. **Connect by address**
there tries an address you type, such as `192.168.1.20` (add the port, as in
`192.168.1.20:50000`, when the other computer shows another than 47480 under
*This computer*).

Once paired, you don't need to type it again. Otherdesk keeps the last four
addresses where each paired computer was on the local network, and looks for it
there every few seconds, also after a restart and where computers can't find
each other automatically. If its address changed meanwhile and it still isn't
found, connect by address once more.

## Over the internet

Pair two computers once on the same local network; after that they can find
each other over the internet too, peer to peer with [iroh](https://iroh.computer)
(hole punching, and a relay when that fails), with Otherdesk's own encryption
on top. The clipboard, files, drives and screens work the same from home, the
office or a hotspot.

It is off until you turn it on, on each computer: under **This computer**,
**Over the internet**, choose how they meet.

- **Public servers**: number 0's, the makers of iroh. Nothing to set up; they
  are meant for trying it out.
- **Your own relay**: the address of an
  [iroh-relay](https://github.com/n0-computer/iroh/tree/main/iroh-relay) server
  you run, like `relay.example.com`. Use the same one on each computer.

The line below says when this computer is connected to them, or why it isn't.
`otherdesk internet URL` sets the same thing (`n0` for the public servers,
`off` to stop).

Paired computers tell each other how to be reached every time they connect, so
it doesn't matter which one you turn on first. Two that never did (they were
paired on 0.3.0 or older and haven't connected since) find each other anyway,
without sharing a network again: each waits for the other at a meeting point
on the relay that only the two of them can work out from their pairing. Both
need the same protocol, with the internet on through the same servers.
Until they have met, the computer says under its name that it is being looked
for.

### Behind a company's proxy

Where the internet is only reached through a proxy, Otherdesk uses the one
Windows is set to use, and signs in to it with your Windows account if it asks.
There is nothing to set up. Computers then talk through the relay, over HTTPS,
which is plenty for the clipboard; the screen is slower than on a direct
connection.

The proxy still decides what it lets through. When it turns the relay away, the
line under **Over the internet** says so, and only whoever runs the proxy can
allow it. Some block number 0's public servers; ask them to allow yours, and
whether sharing a clipboard with a computer of your own is fine there. A proxy
that asks for a password of its own isn't supported.

A VPN may also cut a computer off from others on the same network. They then
need the internet to reach each other, even side by side. When the VPN
disconnects, or whoever runs it lets the other computer's address through, they
go back to the local network by themselves.

Under **Paired computers**, a connected computer says whether it's on the
**Local network** or on the internet, directly or through the relay. A computer
is reached while the app runs on it, so not at the Windows sign-in screen before
anyone has signed in. Waking a computer up only works from its own network.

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

In **Screen & streaming**, press **Make a desktop** next
to a paired computer: Otherdesk adds a virtual desktop named after it, and
**Remove desktop** takes it away again. Windows has no public API for that, so
Otherdesk uses Explorer's internal one, whose layout we read from the
marshaling proxy Windows ships for it (`actxprxy.dll`); it is known for
Windows 11 23H2 and 24H2 and later. On other versions, make a desktop with
`Ctrl+Win+D`, name it in Task View (`Win+Tab`), and pick which computer it
shows in the same section. From then on that desktop holds a
full-screen window with the other computer's screen, live; it streams while
the desktop shows and for 30 seconds after you switch away. A hidden
desktop sends at most two pictures a second and pauses
still-picture refinements. The video is made by the graphics card when it can, and
travels over the same encrypted connections as everything else. A screen
bigger than the one showing it is sent at that screen's size (a 2880×1800
notebook as 1728×1080 on a Full HD screen), since more pixels only add
delay. By default, at most two pictures are on their way at once (one to
three with **Delay**). When the network or the other computer falls behind,
pictures are skipped rather than showing ever later.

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

### Playing games on Windows

The **Gaming** [video profile](#how-sharp-how-fast) favors low video delay.
It doesn't take over your mouse or keyboard. You can use **Game** with any
video profile.

Open the game on the other computer. In the full-screen viewer, move to
the tab at the top and click **Game**. The tab and local pointer disappear.
You can hold keys such as W and Shift together and turn the camera as
far as you like with a mouse. Key positions follow the other computer's
layout. Mouse buttons and the wheel still work.

Press **F8** to release the mouse and return to normal typing and pointing.
Use this for chat, menus or switching monitors. F8 stays local during play.
Switching desktops with `Ctrl+Win+←/→`, losing focus or disconnecting also
ends game mode and releases held controls. Select **Game** again to resume.

The viewer uses relative mouse motion. Absolute pointing devices such as
pens cannot steer the camera. Games that reject Windows simulated input
may still ignore controls.

### Choosing a monitor

The main monitor of the other computer shows first. When it has more than
one, a small tab sits at the top middle of the window: point at it and it
opens into a button for each monitor (its number and size, a star on the
main one); click one to see it instead. The pointer and clicks then land on
that monitor.

To move something to another of its monitors (a browser tab, a window, a
file, selected text), drag it there as you would sitting at it: hold the
button, take it to the edge of the picture on the side where that monitor
is, and rest against the edge for a moment. The other monitor shows, the
pointer comes in from that side at the same height, and the drag goes on
there; let go where you want it. As on the computer itself, it only crosses
where a monitor touches that edge, so dragging a window to an outer edge
still snaps it there. `Win+Shift+Left` and `Win+Shift+Right` also move the
window in front to the next monitor.

To have everything on the monitor you see, click **Bring windows here** in the
tab: every window on the others moves to it, minimized and maximized ones too.
Windows on other virtual desktops stay, and so do those of programs running as
administrator if the other computer has no Otherdesk service. The button is
there when that computer had more than one monitor on as you started watching.

The same tab, shown whenever your mouse and keyboard work the other computer,
has a button for each shortcut Windows keeps here: Lock (`Win+L`), Task Manager
(`Ctrl+Shift+Esc`) and, with the service, Security (`Ctrl+Alt+Del`).

Each computer decides whether paired computers may see its screen (the switch
at the top of **Screen & streaming**; CLI: `screen on|off`) and shows who is
watching. CLI: `desktops` lists the desktops,
`desktop new 1` makes one for computer 1, `desktop 2 1` makes desktop 2 show
computer 1, `desktop 2 none` undoes it and `desktop 2 remove` removes it.

### Sound

While another computer's screen shows here, what plays on its speakers plays
on this computer's default output, in step with the picture (sound that
falls behind is skipped rather than heard late). The **Sound** button in the
tab at the top of the screen turns it on and off; so do **Play their sound
here** under **Streaming other screens here** and `hear on|off` in
`otherdesk run`. Sound stops while another desktop shows, and nothing is
captured while nobody listens. **Let
them hear this computer's sound** under screen sharing (`sound on|off`)
keeps a computer's sound to itself. It plays one way only, from the
computer shown to the one watching it. There's no microphone.

When both computers support it, sound travels over a separate encrypted
connection tied to the same paired computer and screen session. This lets
sound continue while a large picture is in transit. If the connection
can't open or a write fails, sound travels with the pictures again.

### Connection stats

The bottom of the tab at the top of the screen says how good the connection
is, with four bars and its numbers: the delay, megabits a second and
pictures a second. To keep them in sight, press **Stats** in the same tab:
they stay in a small pill in the top right corner of the screen, which the
mouse goes through and which fades almost away when the pointer comes near.
**Keep connection stats on their screen** under **Streaming other screens
here** and `stats on|off` in `otherdesk run` do the same. The choice applies
to every computer's screen.

While a screen is streaming, open **Screen & streaming** → **Connections**
on the computer you're watching from. The summary shows the route, round
trip, picture size, frame rate and data rate. A **Fallback** line explains
when Otherdesk had to change how it sends the picture. Choose **Details**
for that computer, or type `diagnostics` in `otherdesk run` for a summary
of streams in that session.

- **Format** and **Acceleration** show the codec and color detail in use,
  and whether the other computer encodes and this one decodes in hardware
  or software. A two-stream picture can use a mix of both.
- **Frame rate** compares the host's current target with the pictures the
  viewer actually presents. Check **limited by** for a reason such as the
  display refresh rate, encoder, decoder or network. A still screen needs
  few updates. Switching away to read the numbers can itself lower the
  target to 2 fps, so use **Stats** to watch the rate during motion.
- **Pictures** counts received, decoded and locally skipped pictures and
  shows how many are in flight. **Stream round trip** includes queued data.
  Compare it with the connection round trip above to spot delays while
  pictures are being sent.
- **Host p95**, **Local decode p95** and **Local display p95** separate
  capture, video processing, sending, queues and presentation. **Frame
  intervals** shows gaps between pictures. A p95 of 12 ms means 95% of
  samples took at most 12 ms; p99 covers 99%. Timings appear as samples
  become available.
- **Input** shows the longest local queue wait and the host's time to apply
  input. Neither measures the time from a key press to a visible change.
  **receipt to Present** ends at the viewer's presentation call, before
  accounting for the physical display's refresh.

### Locked, signing in, UAC prompts: the service

Windows keeps the lock and sign-in screens, UAC prompts and programs run as
administrator away from ordinary programs. To reach them, install the
Otherdesk service on the computer whose screen is shown: **Install** under
"Also on the lock screen and UAC prompts" in **Screen & streaming**, or, in a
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

While you watch a computer's screen, neither it nor its monitors go to sleep
by themselves; when you stop, its own power settings apply again.

### How sharp, how fast

On the computer you watch from, open **Screen & streaming** → **Streaming
other screens here**. Choose a **Video profile** for all the screens you
watch here. Changing video settings restarts an active stream. You can
change sound and stats without restarting it.

| Video profile | When to use it | Quality | Delay |
|---|---|---|---|
| **Automatic** (default) | Switch between reading and moving around. Otherdesk can trade color detail for responsiveness. | Auto | Normal |
| **Productivity** | Read text or work with fine lines, even if motion slows down. | Auto | Normal |
| **Smooth** | Watch video or scroll quickly. Fine detail can soften during motion. | Motion | Normal |
| **Gaming** | Favor low video delay. Turn on [game controls](#playing-games-on-windows) separately. | Motion | Lowest |

An update keeps your previous quality choice. Selecting a profile resets
**Quality** and **Delay** to the values above, including when you switch
back from **Lossless**. It keeps your other settings. To use a profile's
defaults for frame rate and color, set those two controls to **Auto**.

#### Advanced

- **Quality**: **Auto** adjusts the frame rate and queued data to protect
  fine detail. **Motion** also allows more compression while the picture
  changes (formerly **Prefer smoother motion**). For a fixed quality,
  choose **Best** on a fast connection, **Balanced** to use less data or
  **Data saver** for a slow connection.
- **Lossless** under **Quality** sends changed 64×64 tiles compressed with
  [zstd](https://facebook.github.io/zstd/) instead of video. It preserves
  the pixels at the size sent, but fast motion can need a lot of bandwidth.
  Color, acceleration and codec controls stay hidden until you return to
  video. Choose a **Saved video profile** to switch back.
- **Frame rate (fps)**: choose **Auto**, **30**, **60**, **90** or
  **120**. **Auto** adapts: it requests up to 60 fps for Automatic and
  Productivity, 120 for Smooth and Gaming, or 30 with Data saver. The
  stream starts at 60 fps or less and goes higher when the host's hardware
  encoder and the viewer's hardware decoder keep up during motion; the
  connection and the computers can lower it again.
  A number is a fixed rate: the host sends that many pictures a second
  from the start, sending the same picture again while the screen is
  still, so motion starts at full speed and the rate never steps down.
  Pictures that don't fit in time are skipped instead of queued, so a
  computer or connection too slow for the rate shows fewer pictures, not
  a delay. Repeating the picture keeps the host's video encoder and the
  viewer's decoder working all the time, which uses more power on both.
  Both displays' refresh rates still limit either choice; an unknown rate
  counts as 60 Hz. Check [connection stats](#connection-stats) for the
  actual rate.
- **Color detail**: **4:4:4** uses two video streams to keep color at every
  pixel, useful for small colored text. **4:2:0** uses one stream and less
  color detail. With **Auto**, Smooth and Gaming favor one stream, as
  does a fixed **Frame rate (fps)**; otherwise Automatic and Productivity
  try full color first. Both computers must be
  able to process two streams for 4:4:4.
- **Hardware acceleration**: leave it on **Auto** to use video hardware
  where available. If video misbehaves, try **Off** to request software
  encoding and decoding. This can slow the stream. Windows may still use
  the graphics card to capture and display the screen.
- **Codec**: leave it on **Auto** or request **H.264**, **HEVC** or **AV1**.
  Available codecs depend on both computers, their drivers and the codecs
  installed in Windows. If a preference can't be used, Otherdesk can try
  another format. See **Connections** for the result.
- **Delay** limits pictures in flight. **Lowest** allows one and can stutter
  if the connection or decoder falls behind. **Normal** allows two and
  **Smoothest** three, trading extra delay for steadier motion.
- **Resolution**: **Match this screen** asks the other computer to match
  this screen's shape while you're watching. **Virtual display** shows it at
  this screen's exact size and refresh rate instead, on an extra monitor
  (see [Virtual display](#virtual-display)). **Keep theirs** leaves the
  remote monitor alone. With the first and the last, the picture can be
  resized to fit.

In `otherdesk run`, type `settings` to see your choices. For example, type
`profile smooth` and then `fps 60` to favor motion but cap it at 60 fps.
The commands take one value each:

```text
profile automatic|productivity|smooth|gaming
quality auto|motion|best|balanced|saver|lossless
fps auto|30|60|90|120
chroma auto|4:4:4|4:2:0
acceleration auto|off
codec auto|h264|hevc|av1
delay 1|2|3
resolution match|virtual|keep
monitors unchanged|secondary|off
```

#### Virtual display

A computer whose monitor has fewer pixels than this screen looks soft here:
its picture is enlarged to fit. With **Resolution** on **Virtual display**, it
shows itself on a monitor that exists only in Windows, with this screen's size
and refresh rate, so each of its pixels is one pixel here, with no black bars.

- The other computer needs the virtual display driver, a box in its setup
  that starts unticked, and the Otherdesk service. The driver is
  [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver),
  which Otherdesk doesn't make; Windows asks whether you trust its signer,
  SignPath Foundation. It is offered on x64 computers only: on ARM ones it
  has been reported not to install or not to show its monitor. This computer
  needs nothing extra, whatever its processor.
- **Their own monitors**, which shows under **Resolution** once **Virtual
  display** is chosen, says what the other computer's monitors do meanwhile:
  - **Unchanged**: nothing changes on them. The virtual display is one more
    monitor, to the right of theirs, and starts with only the wallpaper: the
    taskbar and new windows stay on their main one, unless Windows there is
    set to show the taskbar on all displays. Suits using both computers side
    by side. **Bring windows here**, in the tab at the top, moves the windows
    there onto it ([Choosing a monitor](#choosing-a-monitor)).
  - **Secondary** (at first): they stay on, but the virtual display is the
    main one, with the taskbar and new windows. Windows open on the others
    stay there; change monitor to see them, or move them with **Bring windows
    here**.
  - **Off**: they turn off, and every window is on the virtual display. Suits
    being away from that computer. Its screens stay black for whoever
    is there until you leave.
- When you leave, it waits for you for up to 10 minutes, so coming back takes
  no longer than usual. With **Secondary** and **Off** it goes away sooner if
  someone uses that computer's mouse or keyboard while nobody watches: its
  windows move to a monitor they can see, and the monitors and the taskbar go
  back to how they were. With **Unchanged** it stays the 10 minutes.
- If the screen host or the service stops halfway, it goes away by itself. If
  it ever stays, run `otherdesk virtual-display off` there as administrator.
- Everything may look small the first time: set the scale in the other
  computer's Settings → Display while you watch it. Windows remembers it for
  the virtual display.
- While two computers watch at once, the size and the choice for the monitors
  of the first one stay.
- Where the virtual display can't be used, the screen shows anyway, matched or
  not as chosen before, and **Connections** says why.
- While it is on, any program on that computer can send the driver commands,
  such as to change how many virtual displays there are. Otherdesk doesn't use
  that way in, but can't close it.

`otherdesk virtual-display status` says whether it is installed and on, and
`otherdesk virtual-display uninstall`, as administrator, removes the driver.
Uninstalling Otherdesk removes it too, if Otherdesk installed it.

#### What makes it sharp

- **Still pictures refined.** Auto and Motion wait for a quiet interval and
  an empty video queue before refining. When scrolling vertically at native
  resolution with H.264, they can reuse verified areas of the picture and
  send just the newly exposed pixels and edits. After such a scroll, small
  strips restore the exact picture while the screen stays still. Resized
  streams, GPU-only frames and complex motion use regular video.
- **Scaling.** On Windows, supported single-stream video can use Direct3D 11
  to resize and convert pictures. The host uses a CPU path for HDR, rotated
  displays or incompatible hardware when preparing the picture for the
  encoder. The CPU scaler shrinks by pixel coverage; the viewer can use a
  Catmull-Rom filter to enlarge a smaller desktop.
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
  restarts).
- **HDR shown right.** A monitor in HDR is captured as Windows composes it,
  in 16-bit floating point, and brought back to ordinary colors using the
  SDR content brightness set in its display settings: windows look the
  same as they do there, not washed out. Things brighter than that (HDR
  video, games) are clipped to white.

These earlier codec measurements predate 0.5.0. They compare a 2880×1800
screen of text sent at 1728×1080 (Snapdragon X encoder, Microsoft's software
decoder) against the screen shrunk exactly. PSNR in dB is over every pixel /
over the edges of text; higher is better. These figures cover codec work,
not performance between two computers:

| | Moving (text scrolling) | Still | Data while moving | Encode + decode a picture |
|---|---|---|---|---|
| Before (4:2:0, 13 Mbit/s, block averaging) | 25.1 / 15.3 | 25.0 / 15.2 | 13 Mbit/s | 8.6 + 6.1 ms |
| Data saver | 35.4 / 26.9 | 43.7 / 36.7 | 4 Mbit/s (30 a second) | 8.9 + 7.5 ms |
| Balanced | 39.7 / 31.7 | 48.3 / 42.9 | 21 Mbit/s | 9.3 + 7.8 ms |
| Best (LAN) | 44.4 / 37.5 | 51.1 / 47.0 | 47 Mbit/s | 9.8 + 9.1 ms |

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
- [x] Reach paired computers over the internet, peer to peer
- [ ] Tray app and settings (started: tray icon, computers found and paired)
- [x] Shared clipboard: text and images (Windows)
- [x] Shared clipboard: files and folders of any size, sent when pasted, with an optional size limit (Windows)
- [ ] Trust computers signed in to the same Microsoft account without a code
- [x] Windows: detect virtual desktop switches
- [x] Bind a virtual desktop to a peer
- [x] Show the peer's screen on its desktop (Windows)
- [x] Mouse and keyboard on the peer's screen (Windows)
- [x] Pick which of the other computer's monitors to see
- [x] Drag things from one of the other computer's monitors to another
- [x] The other computer's files in Explorer, next to This PC, its drives as disks (Windows, with WinFsp)
- [x] Adapt video quality to the network
- [x] The lock and sign-in screens, UAC prompts and Ctrl+Alt+Del, with a Windows service
- [x] Wake a paired computer over the network (Wake-on-LAN)
- [x] The other computer's sound, while its screen shows
- [ ] Linux and macOS

## Related projects

Otherdesk stands on ideas from
[Deskflow](https://github.com/deskflow/deskflow),
[Input Leap](https://github.com/input-leap/input-leap),
[lan-mouse](https://github.com/feschber/lan-mouse) and Microsoft's
Mouse Without Borders, which share a mouse and keyboard by moving the pointer
past the edge of the screen. Otherdesk instead ties each computer to a
virtual desktop, so you move between machines the way you already move between
desktops.
