---
name: version-update
description: Use when bumping Otherdesk's version, shipping or publishing a release (release branch, pull requests into dev and main, setups built on this computer, tag and GitHub release), or writing its CHANGELOG and the What's New notes the app shows after an update.
---

# Version update (Otherdesk)

Ship a version from `dev` all the way to a GitHub release:

1. bump the version and write `CHANGELOG.md` and the What's New notes, on a release branch;
2. pull request into `dev`, merge;
3. pull request from `dev` into `main`, merge;
4. on this computer, from `main`: build both setups, tag `vX.Y.Z`, publish the GitHub release.

There is no pipeline, on purpose (no Actions minutes): every build and the upload happen here,
through `scripts/release.ps1`.

## Input

`patch`, `minor` or `major`; `patch` when none is given. An explicit version such as `0.2.0` is
used as given. Plain `X.Y.Z` only: Inno Setup's `VersionInfoVersion` and the .exe resources take
numbers, not pre-release tags.

If the user only asks for the notes or the bump ("prepare 0.3.0"), stop after step 6 (merged into
`dev`) and say what is left.

## 0. Before starting

- `gh auth status` is signed in with permission to push and publish.
- The working tree is clean (`git status --porcelain` prints nothing).
- `git fetch origin --tags`, then start from `origin/dev`: a new branch `release/X.Y.Z` from it,
  or, in a worktree session that already has its own branch with no commits of its own,
  `git rebase origin/dev` onto it. Never start from `main`.
- `git log --oneline origin/main..origin/dev` is what this release ships. If it's empty, there is
  nothing to release: say so and stop.

## 1. The new version

Read `version = "X.Y.Z"` under `[workspace.package]` in the root `Cargo.toml` and bump it:

- `patch`: Z + 1 (fixes only)
- `minor`: Y + 1, Z = 0 (anything new)
- `major`: X + 1, Y = Z = 0

While Otherdesk is 0.x, a change to `PROTOCOL_VERSION` (`crates/otherdesk-proto`) is at least a
minor: computers on different protocols don't talk to each other.

The tag must not exist yet: `git rev-parse -q --verify refs/tags/vX.Y.Z` prints nothing and
`gh release view vX.Y.Z` fails.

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

1. Gather what changed: `git log --oneline vLAST..origin/dev` (the tags are on `main`'s merge
   commits; this still lists exactly what's new) and what's already under `## [Unreleased]`.
2. Rename `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD` (today) and put a fresh, empty
   `## [Unreleased]` above it. Update the compare links at the bottom, if there are any.
3. Keep a Changelog groups: **Added**, **Changed**, **Fixed**, **Removed**, **Security**. Each
   bullet is a whole English sentence about the result, not the branch history: something built
   and fixed inside the same release is one **Added** entry; **Fixed** is for problems a released
   version had.

## 4. docs/USER_CHANGELOG.md (What's New, for people)

Built into the app (`crates/otherdesk-app/src/whats_new.rs`), which shows the running version's
entry once after an update, and again from **What's new** under **This computer**. A first install
shows nothing. It is also the GitHub release's notes (`scripts/release.ps1` takes them from here).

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
  no crate names, refactors or tests. A version with nothing visible still gets one short card
  (the release needs notes), such as "Fixes and improvements" with a line on each fix.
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
the version in `Cargo.toml`. Look at the picture: every card has its words. Fix what fails before
going on; say which checks could not run.

## 6. Release commit, pull request into `dev`

1. One commit, `chore(release): X.Y.Z`, with `Cargo.toml`, `Cargo.lock`, `CHANGELOG.md` and
   `docs/USER_CHANGELOG.md` (nothing else).
2. Push the branch and open the pull request into `dev`:

   ```powershell
   git push -u origin HEAD
   gh pr create --base dev --title "chore(release): X.Y.Z" --body-file <notes>
   ```

   The body is the version's `CHANGELOG.md` section, then the attribution line.
3. If `dev` moved since step 0 (`git log HEAD..origin/dev`), rebase onto it, add what came in to
   the CHANGELOG and the notes, check again, and push.
4. Merge it, with a merge commit like every PR here, and delete the release branch:

   ```powershell
   gh pr merge <N> --merge --delete-branch
   ```

   Merging into `dev` needs no extra go-ahead.

## 7. Pull request from `dev` into `main`

**Ask the user once, here**, unless their request already said to publish ("ship it", "lança a
0.3.0"): show the version and the cards of its What's New. Merging into `main` leads straight to
the public release, and every installed copy downloads it within the hour. Their yes covers this
step and step 8.

```powershell
gh pr create --base main --head dev --title "Release X.Y.Z" --body-file <notes>
gh pr merge <N> --merge
```

- The body is the same `CHANGELOG.md` section.
- `--merge` only: a squash or a rebase would give `main` commits `dev` doesn't have, and the next
  release's pull request would conflict.
- Never `--delete-branch` here: it would delete `dev`.
- There is no CI to wait for; the checks were step 5.

Then `git fetch origin --tags` and make sure the release is on `main`:
`git merge-base --is-ancestor <release commit> origin/main`.

## 8. Build and publish, on this computer

From a clean checkout of `origin/main` at the merge commit. `main` is usually checked out in the
main folder, so in a worktree use a detached HEAD:

```powershell
git switch --detach origin/main
.\scripts\release.ps1
```

It takes a while (two release builds, longer in a fresh worktree with an empty `target`): run it
in the background and wait for it to end. It needs Inno Setup 6.6+, the Rust targets and MSVC tools of both
processors, and clang for ARM64 (it finds Visual Studio's; see `scripts/installer.ps1`).

`scripts/release.ps1`:

1. refuses uncommitted changes, a `vX.Y.Z` tag on another commit and a release that exists;
2. checks the version has notes (`cargo test -p otherdesk-app whats_new`) and runs the updater's
   tests (`cargo test -p otherdesk-update`);
3. builds both setups (`scripts/installer.ps1`) into `dist\installer`;
4. writes a `.sha256` for each;
5. tags the commit `vX.Y.Z` (annotated, "Otherdesk X.Y.Z") and pushes the tag;
6. publishes the release "Otherdesk X.Y.Z" with the version's What's New as its notes and
   `Otherdesk-X.Y.Z-x64-setup.exe`, `Otherdesk-X.Y.Z-arm64-setup.exe` and their `.sha256`.

If it stops after the setups are built, fix the cause and run `.\scripts\release.ps1 -SkipBuild`
to reuse them. If it stops after the tag was pushed, running it again is fine: a tag on this same
commit is accepted.

## 9. Verify and report

```powershell
gh release view vX.Y.Z --json tagName,name,isDraft,isPrerelease,assets --jq "{tagName,name,isDraft,isPrerelease,assets:[.assets[].name]}"
gh release list --limit 1
git rev-parse "vX.Y.Z^{commit}" origin/main
```

- Four assets: both setups and both `.sha256`.
- Not a draft, not a pre-release, and **Latest** in the list: that's what installed copies look
  for (`crates/otherdesk-update`).
- The tag is on `origin/main`'s commit.

Then put the worktree back on its branch (`git switch -`) and report: the two pull requests, the
tag, the release's link, and any check that could not run.

Installed copies find the release through GitHub's latest release, download the setup for their
processor, check it and offer **Restart to update**; after the update the app opens What's New.
A tag with a suffix (`v0.2.0-rc1`) makes a pre-release, which the app doesn't offer.

## Rollback

A bad release can't be taken back from copies that already updated. Publish a fixed patch version
the same way; or, before many have it, delete the release (`gh release delete vX.Y.Z`, asking the
user first) so the previous one is the latest again: copies that haven't updated stay where they
are. Keep the tag, so the version number isn't reused.
