# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

<!-- Closest value the schema offers. Otherdesk's window is a native Windows desktop
window drawn on the GPU by the Rune UI framework (Rust), not a browser page and not a
phone app. Desktop-pointer conventions apply; there is no mobile layout. -->

## Users
Two groups, served by one window: technical people (developers, power users) who
set up several computers once and come back to tune streaming, codecs and drives;
and everyday users who just want the other computer on a virtual desktop and the
clipboard shared, without knowing what HEVC or Mbit/s mean. The simple view is the
default; the technical detail (codec, delay, addresses, IDs) is reachable but
tucked away ("advanced").

The window opens from the tray icon, and opens itself when another computer asks
to pair. Most visits are short: check who is connected, pair a new computer,
change one setting, close.

## Product Purpose
Otherdesk turns a Windows virtual desktop into another computer. Switching to a
desktop bound to a paired machine shows that machine's screen full size and hands
it the mouse and keyboard; switching back returns you to your own. The clipboard
(text, images, files and folders) is shared between paired computers, and a paired
computer's files can appear in This PC as a drive of its own.

Success: a person pairs two computers in under a minute, and afterwards forgets
Otherdesk is there because desktops, clipboard and drives just work.

## Positioning
Unlike Deskflow, Input Leap or Mouse Without Borders, which move the pointer past
a screen edge, Otherdesk ties each computer to a virtual desktop: your desktop
switcher becomes the KVM. Everything travels over Noise-encrypted connections
between computers that have compared a 6-digit pairing code.

## Operating Context
- Lives in the Windows system tray; closing the window keeps it running, Quit is in
  the tray menu. Ctrl+W closes the window, Ctrl+Q quits.
- Sits beside Explorer, Task View and Windows Settings on Windows 11.
- Areas people work in: paired and nearby computers (pairing with a code),
  screen sharing and virtual desktops (with the other computer's sound),
  streaming quality (quality preset, delay, codec), the shared clipboard (files on/off, size limit), files/drives (sharing
  this computer's drives, showing others' in This PC via WinFsp), and this
  computer's identity (name, ID, addresses, port).
- Live state matters: who is watching this screen, who has its files open, the
  last clipboard copy, connection status per computer, pairing in progress.

## Capabilities and Constraints
- The window is drawn by Rune (pre-release, pinned revision); the app's own
  titlebar is drawn by the view with Rune's caption buttons.
- Headless scenes (`--scene empty|computers|pairing`, `--snap`) render the window
  without a network for checking the UI.
- Virtual desktops can be made by Otherdesk on Windows 11 23H2+; elsewhere people
  make them and pick which computer each shows.
- Showing another computer's drive needs WinFsp on the computer that looks.
- Both computers must run the same Otherdesk version (protocol 15).
- Sound plays only one way, from the computer shown to the one watching it; no
  microphone.
- Not yet: adaptive quality, Linux and macOS.

## Brand Commitments
- Name: Otherdesk. Tagline: "Turn a virtual desktop into another computer."
- Mark: two interlocking rounded shapes; purple `#6449DB` is *this computer*,
  periwinkle `#8B9CF8` is *the other one* (on dark: `#7E68E8`, `#A3B0FA`). Ink
  `#16151C`, paper `#F1F0F6`. Assets in `assets/brand/`.
- Voice: plain, precise sentences that say what happens ("Copy text or an image here
  and paste it on any paired computer that's connected."); technical terms only
  with what they mean for the person.
- The viewer's notch is dark frosted glass with a soft shadow and spring motion.
- Must not look like a gamer/RGB control panel: no neon, no exaggerated glow.

## Evidence on Hand
The performance tables in docs/GUIDE.md (PSNR, bitrates per quality preset) are real
measurements. No customers, testimonials or usage numbers exist; do not invent any.

## Product Principles
1. The desktop switcher is the interface; the window is where you set it up and
   check on it, then leave.
2. Say what will happen, in plain words, before any technical term.
3. Trust is visible: who is paired, who is watching, who has your files open.
4. Simple by default, precise on request.

## Accessibility & Inclusion
Every control keeps its role, label and keyboard focus (Rune AccessKit). Follow the
system light/dark setting. Respect Windows' "animation effects" off.
