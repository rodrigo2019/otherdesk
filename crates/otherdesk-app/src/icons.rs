//! The window's icons: one family on a 24-point grid, drawn with round
//! 1.6-point strokes in the colour of the element that holds them.

use rune::Icon;

macro_rules! stroked {
    ($name:literal, $body:literal) => {
        Icon::svg(
            $name,
            concat!(
                r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">"#,
                $body,
                "</svg>"
            ),
        )
    };
}

/// Two desks, one ahead of the other: the overview of every computer.
pub static OVERVIEW: Icon = stroked!(
    "od-overview",
    r#"<rect x="3" y="4" width="11" height="9" rx="2.2"/><path d="M10 17v1.2A1.8 1.8 0 0 0 11.8 20H19a2 2 0 0 0 2-2v-6.2A1.8 1.8 0 0 0 19.2 10H18"/>"#
);

/// A monitor with a picture moving on it.
pub static SCREEN: Icon = stroked!(
    "od-screen",
    r#"<rect x="2.8" y="4" width="18.4" height="12.6" rx="2.2"/><path d="M8.5 20h7M12 16.6V20"/><path d="M10.2 8.4l3.6 1.9-3.6 1.9z"/>"#
);

/// Two bars in a ring: sharing is paused.
pub static PAUSE: Icon = stroked!("od-pause", r#"<circle cx="12" cy="12" r="8.7"/><path d="M9.8 9v6M14.2 9v6"/>"#);

pub static CLIPBOARD: Icon = stroked!(
    "od-clipboard",
    r#"<rect x="5" y="4.5" width="14" height="16.5" rx="2.2"/><path d="M9 4.5V4a1.5 1.5 0 0 1 1.5-1.5h3A1.5 1.5 0 0 1 15 4v.5"/><path d="M9 11h6M9 15h4"/>"#
);

/// A drive with its light on.
pub static FILES: Icon = stroked!(
    "od-files",
    r#"<path d="M3.5 13.5l2.4-7.1A2 2 0 0 1 7.8 5h8.4a2 2 0 0 1 1.9 1.4l2.4 7.1"/><rect x="3.5" y="13.5" width="17" height="6" rx="2"/><path d="M7 16.5h.01M10 16.5h.01"/>"#
);

/// A laptop: this computer.
pub static THIS_COMPUTER: Icon =
    stroked!("od-this", r#"<rect x="4.5" y="5" width="15" height="10.5" rx="1.8"/><path d="M2.5 19h19"/>"#);

pub static LINK: Icon = stroked!(
    "od-link",
    r#"<path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1"/><path d="M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1"/>"#
);

pub static EYE: Icon = stroked!(
    "od-eye",
    r#"<path d="M2.5 12s3.5-6.5 9.5-6.5 9.5 6.5 9.5 6.5-3.5 6.5-9.5 6.5S2.5 12 2.5 12z"/><circle cx="12" cy="12" r="2.8"/>"#
);

pub static FOLDER_OPEN: Icon = stroked!(
    "od-folder-open",
    r#"<path d="M3.5 18V6.5A1.5 1.5 0 0 1 5 5h4l2 2h6.5A1.5 1.5 0 0 1 19 8.5V10"/><path d="M3.5 18l2.3-6.2A1.5 1.5 0 0 1 7.2 10.8H20a1 1 0 0 1 .95 1.3L19 18z"/>"#
);

pub static PLUS: Icon = stroked!("od-plus", r#"<path d="M12 5v14M5 12h14"/>"#);

/// An arrow coming down into a tray: a newer Otherdesk.
pub static UPDATE: Icon = stroked!(
    "od-update",
    r#"<path d="M12 4v10.5M7.8 10.3l4.2 4.2 4.2-4.2"/><path d="M4.5 15.5v2.3A2.2 2.2 0 0 0 6.7 20h10.6a2.2 2.2 0 0 0 2.2-2.2v-2.3"/>"#
);

pub static CHECK: Icon = stroked!("od-check", r#"<path d="M5 12.5l4.5 4.5L19 7.5"/>"#);

pub static WIFI: Icon = stroked!(
    "od-wifi",
    r#"<path d="M2.5 9a14 14 0 0 1 19 0M5.5 12.5a9.5 9.5 0 0 1 13 0M8.6 16a5 5 0 0 1 6.8 0"/><path d="M12 19.5h.01"/>"#
);

pub static SHIELD: Icon = stroked!(
    "od-shield",
    r#"<path d="M12 3l7 2.8v5.4c0 4.6-3 8-7 9.8-4-1.8-7-5.2-7-9.8V5.8z"/><path d="M9 12l2.2 2.2L15.5 10"/>"#
);

pub static WARNING: Icon = stroked!(
    "od-warning",
    r#"<path d="M10.3 4.2L2.8 17.5A2 2 0 0 0 4.5 20.5h15a2 2 0 0 0 1.7-3L13.7 4.2a2 2 0 0 0-3.4 0z"/><path d="M12 9.5v4M12 17h.01"/>"#
);

pub static CHEVRON_DOWN: Icon = stroked!("od-chevron-down", r#"<path d="M6.5 9.5l5.5 5.5 5.5-5.5"/>"#);

pub static CHEVRON_RIGHT: Icon = stroked!("od-chevron-right", r#"<path d="M9.5 6.5l5.5 5.5-5.5 5.5"/>"#);
