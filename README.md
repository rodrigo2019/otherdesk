<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/otherdesk-logo-dark.svg">
    <img src="assets/brand/otherdesk-logo.svg" alt="Otherdesk" height="56">
  </picture>
</h1>

**Turn a virtual desktop into another computer.**

Switch desktops (`Ctrl+Win+←/→`) and you're on your other computer, full screen,
with your mouse and keyboard, and its sound. Switch back and you're on your own again.

<p align="center">
  <img src="assets/demo.gif" alt="A screen recording: a notebook's desktop slides away to a paired computer's screen, a line is typed in its Notepad, Otherdesk's tab at the top shows its three monitors, and the notebook's desktop slides back" width="800">
  <br><sub>Recorded on a notebook: its own desktop, a paired computer's screen, and back.</sub>
</p>

- **Pair with a code.** Both screens show the same 6-digit code; confirm, and
  the two reconnect on their own from then on. Everything is encrypted.
- **On your network or over the internet.** Pair once on the same network,
  turn on **Over the internet** on both, and reach that computer from anywhere,
  peer to peer.
- **Shared clipboard.** Copy text, images, files or folders on one computer,
  paste on the other.
- **Their files in Explorer.** A paired computer's drives show next to This PC.
- **Locked or asleep.** Sign in, unlock and answer administrator prompts on the
  other computer, and wake it up over the network.
- **Updates itself.**

Windows only for now.

## Install

Download the setup from the [latest release](https://github.com/rodrigo2019/otherdesk/releases/latest)
and run it on each computer: `x64` for Intel and AMD, `arm64` for Snapdragon.
Open Otherdesk from the tray, press **Pair** on the other computer, then
**Make a desktop** for it under **Screen**.

The setup isn't signed yet, so Windows shows it as from an unknown publisher.

## More

- [Guide](docs/GUIDE.md): everything it does, in detail
- [What's new](docs/USER_CHANGELOG.md)
- [Building and releasing](docs/DEVELOPMENT.md)

## License

MIT or Apache-2.0, at your option ([LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE)).
