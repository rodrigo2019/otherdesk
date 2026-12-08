//! The newest release on GitHub: `releases/latest` of the repository in
//! `Cargo.toml`, which skips drafts and pre-releases.

use otherdesk_platform::http::{self, Timeouts};
use serde_json::Value;

use crate::Error;
use crate::version::is_plain;

/// The repository releases are published to, from `Cargo.toml`.
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// The architecture this build was compiled for, as the setup's name spells
/// it: each setup installs only on its own kind of processor, so this is the
/// one an installed copy needs.
pub const ARCH: &str = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };

/// What GitHub may answer with, at most: a release with its notes.
const MOST_JSON: usize = 4 << 20;

/// A release, as far as updating needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// Its version, without the tag's `v`.
    pub version: String,
    /// Its page on GitHub, for the notes and a download by hand.
    pub page: String,
    /// This build's setup, when the release has one.
    pub setup: Option<Setup>,
}

/// One setup program attached to a release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setup {
    /// `Otherdesk-<version>-<arch>-setup.exe`.
    pub name: String,
    pub url: String,
    /// In bytes, as GitHub counted them.
    pub size: u64,
    /// Lowercase hex. GitHub's own digest of the upload; or, from a release
    /// made before GitHub kept digests, the `<name>.sha256` next to it.
    pub sha256: Option<String>,
    /// The `<name>.sha256` file, read when there is no digest.
    pub sha256_url: Option<String>,
}

impl Release {
    /// The setup when it can be installed without the browser: a plain
    /// version (it names a file) and a known SHA-256.
    pub fn verifiable_setup(&self) -> Option<(&Setup, &str)> {
        let setup = self.setup.as_ref()?;
        let sha = setup.sha256.as_deref().filter(|h| is_sha256(h))?;
        is_plain(&self.version).then_some((setup, sha))
    }
}

/// `https://api.github.com/repos/<owner>/<repo>/releases/latest`.
pub fn latest_url() -> String {
    format!("https://api.github.com/repos/{}/releases/latest", owner_repo())
}

/// `<owner>/<repo>` from [`REPOSITORY`].
fn owner_repo() -> &'static str {
    REPOSITORY.trim_start_matches("https://github.com/").trim_end_matches('/')
}

/// The name setup has in a release of `version` for this architecture.
pub fn setup_name(version: &str) -> String {
    format!("Otherdesk-{version}-{ARCH}-setup.exe")
}

/// Asks GitHub for the newest release: `None` when there is none yet.
pub fn latest() -> Result<Option<Release>, Error> {
    let url = latest_url();
    let mut json = Vec::new();
    let status = http::get(
        &url,
        &[("Accept", "application/vnd.github+json"), ("X-GitHub-Api-Version", "2022-11-28")],
        Timeouts::default(),
        &mut |piece| {
            if json.len() + piece.len() > MOST_JSON {
                return Err(otherdesk_platform::PlatformError::Os("GitHub's answer is too long".into()));
            }
            json.extend_from_slice(piece);
            Ok(())
        },
    )
    .map_err(|e| Error::Network(e.to_string()))?;
    match status {
        200..=299 => {}
        404 => return Ok(None),
        403 | 429 => return Err(Error::Network("GitHub is limiting how often it can be asked; trying later".into())),
        other => return Err(Error::Network(format!("GitHub answered {other}"))),
    }
    let value: Value = serde_json::from_slice(&json).map_err(|_| Error::Unreadable)?;
    let mut release = parse(&value)?;
    if let Some(setup) = &mut release.setup
        && setup.sha256.is_none()
        && let Some(url) = setup.sha256_url.clone()
    {
        setup.sha256 = fetch_sha256(&url);
    }
    Ok(Some(release))
}

/// Reads GitHub's answer for one release. Addresses that don't lead to
/// this repository on GitHub are left out, as is a setup without one.
pub fn parse(value: &Value) -> Result<Release, Error> {
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
    let tag = text(value, "tag_name").ok_or(Error::Unreadable)?;
    let version = tag.trim().trim_start_matches(['v', 'V']).to_owned();
    let repo = format!("https://github.com/{}/", owner_repo());
    let pages = format!("{repo}releases/");
    let page = text(value, "html_url").filter(|u| u.starts_with(&pages)).unwrap_or_else(|| format!("{repo}releases"));
    let downloads = format!("{repo}releases/download/");
    let assets = value.get("assets").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let asset = |name: &str| {
        assets.iter().find(|a| a.get("name").and_then(Value::as_str) == Some(name)).and_then(|a| {
            let url = text(a, "browser_download_url").filter(|u| u.starts_with(&downloads))?;
            Some((a, url))
        })
    };
    let name = setup_name(&version);
    let setup = asset(&name).and_then(|(a, url)| {
        let size = a.get("size").and_then(Value::as_u64).filter(|&n| n > 0)?;
        let sha256 = text(a, "digest")
            .and_then(|d| d.strip_prefix("sha256:").map(str::to_ascii_lowercase))
            .filter(|h| is_sha256(h));
        let sha256_url = asset(&format!("{name}.sha256")).map(|(_, url)| url);
        Some(Setup { name: name.clone(), url, size, sha256, sha256_url })
    });
    Ok(Release { version, page, setup })
}

/// The hash in a `.sha256` file: its first word, as `sha256sum` and
/// `Get-FileHash` write it.
fn fetch_sha256(url: &str) -> Option<String> {
    let mut text = Vec::new();
    let status = http::get(url, &[], Timeouts::default(), &mut |piece| {
        if text.len() + piece.len() > 4096 {
            return Err(otherdesk_platform::PlatformError::Os("too long".into()));
        }
        text.extend_from_slice(piece);
        Ok(())
    })
    .ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    let word = String::from_utf8_lossy(&text).split_whitespace().next()?.to_ascii_lowercase();
    is_sha256(&word).then_some(word)
}

pub(crate) fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SHA: &str = "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19";

    fn download(name: &str) -> String {
        format!("{REPOSITORY}/releases/download/v0.2.0/{name}")
    }

    #[test]
    fn the_address_comes_from_cargo_toml() {
        assert_eq!(latest_url(), "https://api.github.com/repos/rodrigo2019/otherdesk/releases/latest");
    }

    #[test]
    fn a_release_with_a_digest_is_verifiable() {
        let name = setup_name("0.2.0");
        let release = parse(&json!({
            "tag_name": "v0.2.0",
            "html_url": format!("{REPOSITORY}/releases/tag/v0.2.0"),
            "assets": [
                {"name": "notes.txt", "browser_download_url": download("notes.txt"), "size": 3},
                {"name": name, "browser_download_url": download(&name), "size": 1234,
                 "digest": format!("sha256:{}", SHA.to_uppercase())},
            ],
        }))
        .unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(release.page, format!("{REPOSITORY}/releases/tag/v0.2.0"));
        let (setup, sha) = release.verifiable_setup().unwrap();
        assert_eq!((setup.size, sha), (1234, SHA));
        assert_eq!(setup.url, download(&name));
    }

    #[test]
    fn without_a_digest_the_sha256_file_is_named() {
        let name = setup_name("0.2.0");
        let sidecar = format!("{name}.sha256");
        let release = parse(&json!({
            "tag_name": "v0.2.0",
            "assets": [
                {"name": name, "browser_download_url": download(&name), "size": 10, "digest": null},
                {"name": sidecar, "browser_download_url": download(&sidecar), "size": 90},
            ],
        }))
        .unwrap();
        let setup = release.setup.as_ref().unwrap();
        assert_eq!(setup.sha256, None);
        assert_eq!(setup.sha256_url.as_deref(), Some(download(&sidecar).as_str()));
        assert!(release.verifiable_setup().is_none());
        assert_eq!(release.page, format!("{REPOSITORY}/releases"));
    }

    #[test]
    fn addresses_off_this_repository_are_ignored() {
        let name = setup_name("0.2.0");
        let release = parse(&json!({
            "tag_name": "v0.2.0",
            "html_url": "https://evil.example/releases/",
            "assets": [{"name": name, "browser_download_url": "https://evil.example/setup.exe", "size": 10,
                        "digest": format!("sha256:{SHA}")}],
        }))
        .unwrap();
        assert_eq!(release.setup, None);
        assert_eq!(release.page, format!("{REPOSITORY}/releases"));
    }

    #[test]
    fn a_version_that_cannot_name_a_file_is_not_installed_by_itself() {
        let name = setup_name("0.2.0-rc1");
        let release = parse(&json!({
            "tag_name": "v0.2.0-rc1",
            "assets": [{"name": name, "browser_download_url": download(&name), "size": 10,
                        "digest": format!("sha256:{SHA}")}],
        }))
        .unwrap();
        assert!(release.setup.is_some());
        assert!(release.verifiable_setup().is_none());
    }

    #[test]
    fn an_answer_without_a_tag_is_unreadable() {
        assert!(matches!(parse(&json!({"assets": []})), Err(Error::Unreadable)));
        assert!(matches!(parse(&json!([])), Err(Error::Unreadable)));
    }
    /// Asks the real GitHub: `cargo test -p otherdesk-update -- --ignored`.
    #[test]
    #[ignore = "asks GitHub over the network"]
    fn github_answers() {
        match latest() {
            Ok(Some(release)) => println!("newest: {release:?}"),
            Ok(None) => println!("no release yet"),
            Err(e) => panic!("{e}"),
        }
        let mut n = 0;
        let status = http::get(
            "https://api.github.com/repos/winfsp/winfsp/releases/latest",
            &[("Accept", "application/vnd.github+json")],
            Timeouts::default(),
            &mut |piece| {
                n += piece.len();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(status, 200);
        assert!(n > 100);
    }
}
