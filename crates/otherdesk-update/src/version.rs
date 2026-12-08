//! Reading a version and comparing two.

use std::cmp::Ordering;

/// Reads `"v0.10.2-beta"` as `[0, 10, 2]`, or `None` when no number leads.
///
/// The text is trimmed and one leading `v`/`V` dropped; each dot-separated
/// part counts for its leading digits only, so a pre-release suffix reads
/// as the release it precedes, and the first part without digits ends the
/// version.
pub fn parse_version(text: &str) -> Option<Vec<u64>> {
    let text = text.trim();
    let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
    let mut parts = Vec::new();
    for part in text.split('.') {
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            break;
        }
        parts.push(part[..digits].parse::<u64>().ok()?);
    }
    (!parts.is_empty()).then_some(parts)
}

/// Whether `candidate` is later than `current`, the shorter one padded with
/// zeros (`0.2 == 0.2.0`). Anything unreadable is not newer.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let (Some(newer), Some(running)) = (parse_version(candidate), parse_version(current)) else {
        return false;
    };
    let at = |parts: &[u64], i: usize| parts.get(i).copied().unwrap_or(0);
    (0..newer.len().max(running.len()))
        .map(|i| at(&newer, i).cmp(&at(&running, i)))
        .find(|o| o.is_ne())
        .unwrap_or(Ordering::Equal)
        == Ordering::Greater
}

/// A version that can name a file: one to four dot-separated groups of one
/// to nine digits, nothing else.
pub fn is_plain(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    (1..=4).contains(&parts.len())
        && parts.iter().all(|p| (1..=9).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        for (candidate, current, newer) in [
            ("0.2.0", "0.1.0", true),
            ("0.1.0", "0.1.0", false),
            ("0.1.0", "0.2.0", false),
            ("0.10.0", "0.9.9", true),
            ("1.0.0", "0.99.99", true),
            ("v0.2.0", "0.1.0", true),
            ("0.2", "0.1.9", true),
            ("0.2", "0.2.0", false),
            ("0.2.0-beta", "0.1.0", true),
            ("0.1.0-beta", "0.1.0", false),
            ("garbage", "0.1.0", false),
            ("", "0.1.0", false),
        ] {
            assert_eq!(is_newer(candidate, current), newer, "{candidate} vs {current}");
        }
        assert_eq!(parse_version("v0.10.2-beta"), Some(vec![0, 10, 2]));
        assert_eq!(parse_version(&"9".repeat(5000)), None);
    }

    #[test]
    fn only_plain_versions_name_files() {
        for ok in ["0.3.0", "1", "1.2.3.4", "123456789.0"] {
            assert!(is_plain(ok), "{ok}");
        }
        for bad in ["", "../../evil", "0.3.0-beta", "1.2.3.4.5", "1234567890", "0..1", "v1"] {
            assert!(!is_plain(bad), "{bad}");
        }
    }
}
