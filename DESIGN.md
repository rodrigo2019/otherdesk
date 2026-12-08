# Design

The Otherdesk window, as built in `crates/otherdesk-app/src` (Rust, Rune UI).
Mode: **Operate**. People come to it for short visits: check who is connected,
pair a computer, change one setting, then close the window. The window should feel
like part of Windows 11, quiet and exact. It must not look like a gaming panel or an
AI-made dashboard.

## World

- Windows 11 Settings is the model: a sidebar of pages, and on the right an opaque
  sheet holding groups of rows.
- **Mica** (`WindowBackdrop::Mica`) shows behind the titlebar and the sidebar, and
  only there.
  - The page is an opaque sheet with its top-left corner rounded (10).
  - The window fill turns transparent only while Mica is active and the window
    has focus. Otherwise the window paints `window`.
- No glass cards, gradients on chrome, big-number tiles, uppercase eyebrow labels
  or coloured bars on the selected item.
- The one element that stands out is the **desktop strip** on Overview: the
  virtual desktops drawn as small screens.

## Colour: neutrals carry everything; colour only means something

| Role | Dark | Light | Used for |
|---|---|---|---|
| accent | #7B68EE | #6449DB | what you choose or do: primary button, switch on, the desktop you're on |
| peer | #9AA8FA | #7385F2 (text #4655C8) | another computer that is connected or has a desktop |
| amber | #E6B46F | #A4630F | someone is watching this screen or has its files open |
| coral | #F28B7D | #C4473A | errors and refusals |

These colours are never used as decoration. Amber also puts a dot beside a
sidebar item, so the user can tell from any page that someone else is in this
computer.

Neutrals are warm:

| Surface | Dark | Light |
|---|---|---|
| window | #1B1A1E | #EEEDEB |
| sheet | #232227 | #F9F9F8 |
| group | #2A292F | #FFFFFF |

Text comes in three greys: `text`, `text2` and `text3`. Every value lives in
`theme.rs` as `Palette`.

## Type

- Segoe UI Variable: Display for titles, Text for everything else. Inter is the
  fallback.
- Styles:

  | Style | Size / weight | Notes |
  |---|---|---|
  | Title | 24 / 600 | |
  | Heading | 14 / 600 | |
  | Body | 13 / 400 | line height 19 |
  | Caption | 12 | |
  | Button | 13 / 500 | |

- The pairing code is 44 / 600 with tabular figures. IDs use the system
  monospace face.
- Labels are in sentence case. Uppercase appears only in computer names, which
  Windows writes that way.

## Layout

- Titlebar 44. Sidebar 228, which shrinks to 60 (icons only, with tooltips)
  below 760 wide. Navigation items are 36 high.
- Page content is at most 760 wide, with side padding of 36 and 30 between
  sections. The page header stays fixed at the top and is opaque.
- A group has radius 10 and a 1px border. Its rows are at least 52 high with
  16px side padding. The hairlines between rows start at the text, not at the
  edge.

## Components (`widgets.rs`)

- `group` and `item`: a title, a caption and trailing controls.
- `switch_row`: the whole row is the switch (role switch).
- `segmented`: the selected option sits on a thumb that slides between options.
- Buttons are 30 high with radius 6. There are three kinds:
  - **Primary**: at most one per group.
  - **Secondary**.
  - **Quiet**: for rare or destructive actions, such as Unpair.
- Presence marks:
  - a filled peer dot when the computer is here;
  - a dashed ring while it is being reached;
  - a hollow ring when it is away.

## Motion

- Movement uses Rune `motion`:
  - SNAPPY for switches and tracks;
  - LEAD for the sidebar selection and the segmented thumb, which slide;
  - a short offset-and-fade between pages.
- Buttons scale to 0.97 when pressed. Nothing else moves for decoration.

## Behaviour

- Pages: Overview, Screen & streaming, Clipboard, Files, This computer.
  Ctrl+1 to Ctrl+5 switch between them.
- A pending pairing replaces the page, whichever page is open.
- Technical settings stay behind disclosure: delay and codec are under
  "Advanced", and addresses and the ID are on This computer.
- To check a change, render sample scenes with `--snap … --scene <name>`.
  Renders without a window don't show Mica. To see it, open a scene in a real
  window with `--scene <name>`; that skips the network and the tray icon.
