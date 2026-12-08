---
name: version-update
description: Use when bumping Otherdesk's version, preparing or publishing a release, or writing its CHANGELOG and the What's New notes the app shows after an update.
---

# Version update (Otherdesk)

Bump the version where it lives, turn `[Unreleased]` in `CHANGELOG.md` into the new version's
section, write the What's New notes, check, and publish the setups as a GitHub release.

## Input

`patch`, `minor` or `major`; `patch` when none is given. An explicit version such as `0.2.0` is
used as given. Plain `X.Y.Z` only: Inno Setup's `VersionInfoVersion` and the .exe resources take
numbers, not pre-release tags.

## 1. The new version

Read `version = "X.Y.Z"` under `[workspace.package]` in the root `Cargo.toml` and bump it:

- `patch`: Z + 1 (fixes only)
- `minor`: Y + 1, Z = 0 (anything new)
- `major`: X + 1, Y = Z = 0

While Otherdesk is 0.x, a change to `PROTOCOL_VERSION` (`crates/otherdesk-proto`) is at least a
minor: computers on different protocols don't talk to each other.

## 2. Where it's spelled

It has one home; everything else follows it:

| Where | How it gets the version |
| --- | --- |
| `Cargo.toml` (root), `[workspace.package] version` | **Change it here.** Every crate has `version.workspace = true`. |
| `Cargo.lock` | Any `cargo build` rewrites it; commit it, the setup builds with `--locked`. |
| `otherdesk-app.exe`, `otherdesk.exe` | `build.rs` (winresource) puts `CARGO_PKG_VERSION` in FileVersion and ProductVersion. |
| The app (This computer, What's New) | `whats_new::VERSION` is `env!("CARGO_PKG_VERSION")`. |
| `otherdesk --version` | clap's `version`, from the package. |
| The setups | `scripts/installer.ps1` reads the workspace version and passes `/DMyAppVersion=`; the files are `Otherdesk-X.Y.Z-x64-setup.exe` and `-arm64-setup.exe`. |
| Updates | `otherdesk-update` compares `CURRENT` (the same version) with GitHub's latest release tag. |

Then `git grep -n "<old version>"` and change only what names the *current* version. Leave
history alone: older `CHANGELOG.md` sections and older What's New entries.

## 3. CHANGELOG.md (for developers)

1. Gather what changed: `git log --oneline vLAST..HEAD` (all of history for the first release)
   and what's already under `## [Unreleased]`.
2. Rename `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD` (today) and put a fresh, empty
   `## [Unreleased]` above it. Update the compare links at the bottom.
3. Keep a Changelog groups: **Added**, **Changed**, **Fixed**, **Removed**, **Security**. Each
   bullet is a whole English sentence about the result, not the branch history: something built
   and fixed inside the same release is one **Added** entry; **Fixed** is for problems a released
   version had.

## 4. docs/USER_CHANGELOG.md (What's New, for people)

Built into the app (`crates/otherdesk-app/src/whats_new.rs`), which shows the running version's
entry once after an update, and again from **What's new** under **This computer**. A first install
shows nothing.

Add the new version at the top, below the header, with the same date as its CHANGELOG section,
written out (`December 8, 2026`):

```markdown
## Version X.Y.Z - Month D, YYYY

### A short title for one thing that changed

One or two sentences on what people can now do, or what works better, and where. Name buttons
and pages as the app writes them, in **bold**.

- Bullets work too, for a list of small fixes.

---
```

- Each `###` is a card; two to five per version. Only what someone using the app can notice:
  no crate names, refactors or tests.
- Say it plainly and in the second person ("you can…"), present tense.
- `**bold**` for the app's own labels; no links, images or other markdown.

## 5. Check

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p otherdesk-app -- --snap target/whats-new.png --scene whats-new
```

`cargo test -p otherdesk-app whats_new` fails when the notes or the CHANGELOG have no entry for
the version in `Cargo.toml`. Look at the picture: every card has its words. Say which checks could
not run.

## 6. Commit

`chore(release): X.Y.Z` with `Cargo.toml`, `Cargo.lock`, `CHANGELOG.md` and
`docs/USER_CHANGELOG.md`, merged into `main`.

## 7. Publish

Ask the user first: a release is public, and every installed copy will download it within the
hour. Then, from a clean checkout of `main` at that commit:

```powershell
.\scripts\release.ps1
```

It runs here, not in GitHub Actions (there is no release workflow, on purpose: no Actions
minutes). It checks that the version has notes (`cargo test -p otherdesk-app whats_new`) and runs
the updater's tests, builds both setups (`scripts/installer.ps1`), tags the commit `vX.Y.Z` and
pushes the tag, and publishes the release with `Otherdesk-X.Y.Z-x64-setup.exe`,
`Otherdesk-X.Y.Z-arm64-setup.exe`, a `.sha256` for each, and the version's What's New as its
notes. It refuses uncommitted changes, a tag on another commit and a release that already exists.
Check it with `gh release view vX.Y.Z`.

Installed copies find it through GitHub's latest release (`crates/otherdesk-update`), download
the setup for their processor, check it and offer **Restart to update**; after the update the app
opens What's New. A tag with a suffix (`v0.2.0-rc1`) makes a pre-release, which the app doesn't
offer.

**Rollback:** a bad release can't be taken back from copies that already updated. Publish a fixed
patch version; or, before many have it, delete the release (`gh release delete vX.Y.Z`) so the
previous one is the latest again: copies that haven't updated stay where they are.
