//! What's New: the release notes of the version running, shown once after
//! an update and on demand from This computer.
//!
//! The notes are `docs/USER_CHANGELOG.md`, built into the app. It is
//! markdown with a few conventions:
//!
//! - `## Version X.Y.Z - <date>` starts a version; `---` ends it.
//! - Each `###` is a card: a title and what's under it.
//! - Under a card, paragraphs and `- ` bullets, with `**bold**`.
//!
//! Which version's notes were last shown is kept in `seen-version` in the
//! app's folder (`%APPDATA%\Otherdesk`).

use std::path::{Path, PathBuf};

use rune::{El, Span, col, el, rich, row, text};

use crate::Ui;
use crate::theme::{Palette, ty};
use crate::widgets::{Kind, act, button, group, section};

/// This build's version: `[workspace.package] version` in the root Cargo.toml.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const NOTES: &str = include_str!("../../../docs/USER_CHANGELOG.md");

/// One version's notes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    /// As written in the heading.
    pub date: String,
    pub cards: Vec<Card>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub title: String,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Paragraph(Inline),
    Bullet(Inline),
}

/// Text with the byte ranges written in `**bold**`, the markers taken out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Inline {
    pub text: String,
    pub bold: Vec<(usize, usize)>,
}

impl Inline {
    fn parse(source: &str) -> Inline {
        let mut out = Inline::default();
        let mut start = None;
        for (i, part) in source.split("**").enumerate() {
            // Odd parts sit between a pair of markers; an unpaired last one
            // is left as written.
            if i > 0 {
                match start.take() {
                    Some(s) => out.bold.push((s, out.text.len())),
                    None => start = Some(out.text.len()),
                }
            }
            out.text.push_str(part);
        }
        if let Some(s) = start {
            out.text.insert_str(s, "**");
        }
        out
    }
}

/// The notes of `version`, if the built-in file has them.
pub fn notes_for(version: &str) -> Option<Release> {
    parse(NOTES).into_iter().find(|r| r.version == version)
}

/// Every version in `source`, newest first as written.
pub fn parse(source: &str) -> Vec<Release> {
    let mut releases: Vec<Release> = Vec::new();
    // The paragraph being gathered, and whether it's a bullet.
    let mut pending: Option<(String, bool)> = None;
    let mut inside = false;

    fn flush(releases: &mut [Release], pending: &mut Option<(String, bool)>) {
        let Some((words, bullet)) = pending.take() else { return };
        let Some(card) = releases.last_mut().and_then(|r| r.cards.last_mut()) else { return };
        let inline = Inline::parse(&words);
        card.blocks.push(if bullet { Block::Bullet(inline) } else { Block::Paragraph(inline) });
    }

    for line in source.lines() {
        let line = line.trim_end();
        if let Some(heading) = line.strip_prefix("## Version ") {
            flush(&mut releases, &mut pending);
            let (version, date) = heading.split_once(" - ").unwrap_or((heading, ""));
            releases.push(Release { version: version.trim().into(), date: date.trim().into(), cards: vec![] });
            inside = true;
        } else if !inside {
            continue;
        } else if line == "---" {
            flush(&mut releases, &mut pending);
            inside = false;
        } else if let Some(title) = line.strip_prefix("### ") {
            flush(&mut releases, &mut pending);
            if let Some(r) = releases.last_mut() {
                r.cards.push(Card { title: title.trim().into(), blocks: vec![] });
            }
        } else if let Some(item) = line.strip_prefix("- ") {
            flush(&mut releases, &mut pending);
            pending = Some((item.trim().into(), true));
        } else if line.trim().is_empty() {
            flush(&mut releases, &mut pending);
        } else {
            // The next line of a paragraph or bullet.
            match &mut pending {
                Some((words, _)) => {
                    words.push(' ');
                    words.push_str(line.trim());
                }
                None => pending = Some((line.trim().into(), false)),
            }
        }
    }
    flush(&mut releases, &mut pending);
    releases
}

/// What a launch does about the notes of the version running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    /// The notes were already seen: nothing.
    Nothing,
    /// A first install, or a version without notes (a local build):
    /// remember this version without showing anything. Release notes mean
    /// nothing to someone who hasn't used the app yet.
    Remember,
    /// An update: show the notes, and remember once they're closed.
    Show,
}

/// Decides what this launch does.
///
/// - `seen`: the version whose notes were last shown (or remembered).
/// - `returning`: Otherdesk was used here before this launch. A copy
///   updated from a version without What's New has no `seen` yet, and must
///   still be shown the notes of the version it updated to.
/// - `has_notes`: the notes have an entry for `current`.
pub fn on_launch(seen: Option<&str>, returning: bool, current: &str, has_notes: bool) -> Launch {
    match seen {
        Some(seen) if seen == current => Launch::Nothing,
        None if !returning => Launch::Remember,
        _ if !has_notes => Launch::Remember,
        _ => Launch::Show,
    }
}

fn seen_file(home: &Path) -> PathBuf {
    home.join("seen-version")
}

/// The version whose notes were last shown here.
pub fn seen(home: &Path) -> Option<String> {
    let text = std::fs::read_to_string(seen_file(home)).ok()?;
    Some(text.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Remembers that this version's notes were shown.
pub fn remember(home: &Path) {
    let _ = std::fs::create_dir_all(home);
    if let Err(e) = std::fs::write(seen_file(home), VERSION) {
        crate::log::note(&format!("couldn't remember the version whose notes were shown: {e}"));
    }
}

/// Whether Otherdesk was used in `home` before: it has an identity.
pub fn returning(home: &Path) -> bool {
    home.join("identity.key").exists()
}

/// Decides at launch, before the node creates an identity, whether the
/// notes open; remembers the version when they don't need to.
pub fn decide(home: &Path) -> bool {
    match on_launch(seen(home).as_deref(), returning(home), VERSION, notes_for(VERSION).is_some()) {
        Launch::Nothing => false,
        Launch::Remember => {
            remember(home);
            false
        }
        Launch::Show => true,
    }
}

/// Closes the notes and remembers they were seen.
pub fn close(s: &mut Ui) {
    s.whats_new = false;
    if !s.sample {
        remember(&otherdesk_core::default_home());
    }
}

/// The notes in the sheet: a page of their own, with the version and date
/// at the top and Done at the end.
pub fn view(s: &Ui, p: &Palette) -> El {
    let release = s.notes.as_ref();
    let date = release.map(|r| r.date.clone()).filter(|d| !d.is_empty());

    let mut header = col()
        .key("header")
        .w_full()
        .px(36.0)
        .pt(26.0)
        .pb(14.0)
        .gap(4.0)
        .sticky_top(0.0)
        .paint_order(2)
        .corners([10.0, 0.0, 0.0, 0.0])
        .fill(p.sheet)
        .border_sides([1.0, 0.0, 0.0, 1.0], p.sheet_edge)
        .child(text(format!("What's new in Otherdesk {VERSION}")).role("heading").font(ty::TITLE).color(p.text));
    if let Some(date) = date {
        header = header.child(text(date).font(ty::BODY).color(p.text2));
    }

    let mut content = col().key("sections").w_full().max_w(760.0).px(36.0).pt(10.0).pb(40.0).gap(30.0);
    match release {
        Some(r) => {
            for (i, card) in r.cards.iter().enumerate() {
                content = content.child(card_view(p, i, card));
            }
        }
        None => {
            content =
                content.child(text("There are no notes for this version.").key("none").font(ty::BODY).color(p.text2));
        }
    }
    content = content.child(row().key("actions").w_full().child(el().grow(1.0)).child(button(
        p,
        "whats-new/done",
        "Done",
        Kind::Primary,
        act(|s, _| close(s)),
    )));

    col()
        .key("page/whats-new")
        .role("dialog")
        .label(format!("What's new in Otherdesk {VERSION}"))
        .w_full()
        .child(header)
        .child(content)
}

fn card_view(p: &Palette, i: usize, card: &Card) -> El {
    let key = format!("card{i}");
    let mut body = col().w_full().px(16.0).py(14.0).gap(8.0);
    for (j, block) in card.blocks.iter().enumerate() {
        body = body.child(match block {
            Block::Paragraph(words) => inline(p, words).key(format!("p{j}")),
            Block::Bullet(words) => row()
                .key(format!("p{j}"))
                .w_full()
                .gap(8.0)
                .child(text("•").font(ty::BODY).color(p.text3).a11y_hidden())
                .child(inline(p, words).grow(1.0).min_w(0.0)),
        });
    }
    section(
        &key,
        Some(text(card.title.clone()).key(format!("{key}/heading")).role("heading").font(ty::HEADING).color(p.text)),
        group(p, &key, vec![body]),
    )
}

fn inline(p: &Palette, words: &Inline) -> El {
    let spans = words.bold.iter().map(|&(a, b)| Span::new(a, b).weight(600.0).color(p.text)).collect();
    rich(words.text.clone(), spans).w_full().font(ty::BODY).color(p.text2).selectable(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notes_open_once_after_an_update_and_never_on_a_first_install() {
        // First install: nothing stored at all.
        assert_eq!(on_launch(None, false, "0.2.0", true), Launch::Remember);
        // Updated from a version that predates What's New.
        assert_eq!(on_launch(None, true, "0.2.0", true), Launch::Show);
        // Updated from a version that had it.
        assert_eq!(on_launch(Some("0.1.0"), true, "0.2.0", true), Launch::Show);
        // Already shown.
        assert_eq!(on_launch(Some("0.2.0"), true, "0.2.0", true), Launch::Nothing);
        // A version without notes (a local build) is only remembered.
        assert_eq!(on_launch(Some("0.1.0"), true, "0.2.1", false), Launch::Remember);
    }

    #[test]
    fn the_seen_version_is_kept_in_the_apps_folder() {
        let home = tempfile::tempdir().unwrap();
        assert!(!returning(home.path()));
        assert_eq!(seen(home.path()), None);
        // A first launch remembers the version without showing anything.
        assert!(!decide(home.path()));
        assert_eq!(seen(home.path()).as_deref(), Some(VERSION));
        assert!(!decide(home.path()));
        // Updated from an older version.
        std::fs::write(home.path().join("seen-version"), "0.0.1\n").unwrap();
        std::fs::write(home.path().join("identity.key"), "").unwrap();
        assert_eq!(decide(home.path()), notes_for(VERSION).is_some());
    }

    #[test]
    fn every_release_has_notes_and_a_changelog_section() {
        // Bumping the version means writing what changed, for people and
        // for developers (see .claude/skills/version-update). A pre-release
        // (`0.2.0-rc1`) is never offered as an update, so it needs none.
        if VERSION.contains('-') {
            return;
        }
        let notes = notes_for(VERSION).expect("docs/USER_CHANGELOG.md has no entry for this version");
        assert!(!notes.date.is_empty());
        assert!(!notes.cards.is_empty());
        assert!(notes.cards.iter().all(|c| !c.blocks.is_empty()), "a card without words: {notes:#?}");
        let changelog = include_str!("../../../CHANGELOG.md");
        assert!(changelog.contains(&format!("## [{VERSION}] - ")), "CHANGELOG.md has no section for {VERSION}");
        assert!(changelog.contains("## [Unreleased]"));
    }

    #[test]
    fn notes_are_read_into_cards_paragraphs_and_bullets() {
        let source = "# What's New\n\nIntro, not part of any version.\n\n---\n\n\
            ## Version 0.2.0 - January 5, 2027\n\n\
            ### Faster screens\n\nScreens arrive\nsooner, with **Best** quality.\n\n\
            - One\n- Two **bold**\n\n\
            ### Fixes\n\n- Unpaired **marker\n\n---\n\n\
            ## Version 0.1.0 - December 8, 2026\n\n### First\n\nHello.\n\n---\n";
        let releases = parse(source);
        assert_eq!(releases.len(), 2);
        let r = &releases[0];
        assert_eq!((r.version.as_str(), r.date.as_str()), ("0.2.0", "January 5, 2027"));
        assert_eq!(r.cards.len(), 2);
        assert_eq!(r.cards[0].title, "Faster screens");
        let Block::Paragraph(p) = &r.cards[0].blocks[0] else { panic!() };
        assert_eq!(p.text, "Screens arrive sooner, with Best quality.");
        assert_eq!(&p.text[p.bold[0].0..p.bold[0].1], "Best");
        assert_eq!(r.cards[0].blocks[1], Block::Bullet(Inline { text: "One".into(), bold: vec![] }));
        let Block::Bullet(two) = &r.cards[0].blocks[2] else { panic!() };
        assert_eq!(&two.text[two.bold[0].0..two.bold[0].1], "bold");
        let Block::Bullet(odd) = &r.cards[1].blocks[0] else { panic!() };
        assert_eq!(odd.text, "Unpaired **marker");
        assert!(odd.bold.is_empty());
        assert_eq!(releases[1].cards[0].title, "First");
    }
}
