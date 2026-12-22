//! The proxy the OS is set to use, and signing in to it as the person who
//! is signed in to the computer, as browsers do.

#[cfg(not(windows))]
use crate::PlatformError;
use crate::Result;

/// A proxy server on this network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proxy {
    /// Its name or address (an IPv6 one without brackets).
    pub host: String,
    pub port: u16,
}

/// The proxies to try for the `https://` address `url`, best first, as the
/// OS is set up right now (its setup script and automatic detection
/// included). None: straight there. It may take seconds, waiting for the
/// network.
pub fn proxies_for(url: &str) -> Result<Vec<Proxy>> {
    #[cfg(windows)]
    return crate::win32::proxy::proxies_for(url);
    #[cfg(not(windows))]
    {
        let _ = url;
        Ok(Vec::new())
    }
}

/// A way of signing in to a proxy that needs no password typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    /// Kerberos, or NTLM where there is none.
    Negotiate,
    Ntlm,
}

impl Scheme {
    /// Its name in `Proxy-Authenticate` and `Proxy-Authorization`.
    pub fn name(self) -> &'static str {
        match self {
            Scheme::Negotiate => "Negotiate",
            Scheme::Ntlm => "NTLM",
        }
    }
}

/// Signing in to one proxy, over one connection.
pub struct SignIn {
    #[cfg(windows)]
    inner: crate::win32::proxy::SignIn,
}

impl SignIn {
    /// As the person running Otherdesk, to the proxy called `host`.
    pub fn new(scheme: Scheme, host: &str) -> Result<SignIn> {
        #[cfg(windows)]
        return Ok(SignIn { inner: crate::win32::proxy::SignIn::new(scheme, host, None)? });
        #[cfg(not(windows))]
        {
            let _ = (scheme, host);
            Err(PlatformError::Unsupported)
        }
    }

    /// As someone made up, for tests: the account they run under may have no
    /// password to sign in with (one used with a PIN, say).
    #[doc(hidden)]
    pub fn as_someone(scheme: Scheme, host: &str) -> Result<SignIn> {
        #[cfg(windows)]
        return Ok(SignIn { inner: crate::win32::proxy::SignIn::new(scheme, host, Some(["ana", "CORP", "made up"]))? });
        #[cfg(not(windows))]
        SignIn::new(scheme, host)
    }

    /// What to send the proxy: first with no `challenge`, then in answer to
    /// each one it sends. It may take seconds, asking the domain.
    pub fn answer(&mut self, challenge: Option<&[u8]>) -> Result<Vec<u8>> {
        #[cfg(windows)]
        return self.inner.answer(challenge);
        #[cfg(not(windows))]
        {
            let _ = challenge;
            Err(PlatformError::Unsupported)
        }
    }
}

/// The proxies in a list as Windows writes them: `a:8080;b`, or one for each
/// kind of address, `http=a:80;https=b:8080`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn listed(list: &str) -> Vec<Proxy> {
    let entries = || list.split([';', ' ', '\t', '\r', '\n']).map(str::trim).filter(|e| !e.is_empty());
    let ours = |entry: &'static str| entries().filter_map(move |e| strip_start(e, entry)).filter_map(one).collect();
    let https: Vec<Proxy> = ours("https=");
    if https.is_empty() { entries().filter(|e| !e.contains('=')).filter_map(one).collect() } else { https }
}

fn strip_start<'a>(text: &'a str, start: &str) -> Option<&'a str> {
    let head = text.get(..start.len())?;
    head.eq_ignore_ascii_case(start).then(|| &text[start.len()..])
}

/// `host:port`, `host` (port 80) or either after `http://`.
fn one(entry: &str) -> Option<Proxy> {
    let entry = entry.split_once("://").map_or(entry, |(_, rest)| rest).trim_end_matches('/');
    let (host, port) = match entry.rsplit_once(':') {
        // An IPv6 address with no port ends in `]`.
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok().filter(|p| *p != 0)?),
        _ => (entry, 80),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty() && !host.eq_ignore_ascii_case("direct")).then(|| Proxy { host: host.to_owned(), port })
}

/// Whether the list of addresses that go without the proxy has `host`:
/// `*` stands for anything, and `<local>` for names without a dot.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn goes_without(host: &str, list: &str) -> bool {
    let host = host.to_ascii_lowercase();
    list.split([';', ' ', ',']).map(str::trim).filter(|e| !e.is_empty()).any(|entry| {
        let entry = entry.to_ascii_lowercase();
        if entry == "<local>" {
            return !host.contains(['.', ':']);
        }
        let entry = entry.split_once("://").map_or(entry.as_str(), |(_, rest)| rest);
        matches(entry.trim_end_matches('/'), &host)
    })
}

fn matches(pattern: &str, text: &str) -> bool {
    let Some((head, rest)) = pattern.split_once('*') else { return pattern == text };
    let Some(tail) = text.strip_prefix(head) else { return false };
    rest.is_empty() || tail.char_indices().any(|(i, _)| matches(rest, &tail[i..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(host: &str, port: u16) -> Proxy {
        Proxy { host: host.into(), port }
    }

    #[test]
    fn lists_read_like_windows_writes_them() {
        for (list, proxies) in [
            ("proxy.corp:8080", vec![proxy("proxy.corp", 8080)]),
            ("a:8080;b:3128", vec![proxy("a", 8080), proxy("b", 3128)]),
            ("http=web:80;HTTPS=secure:8443;ftp=f:21", vec![proxy("secure", 8443)]),
            ("http=web:80", vec![]),
            ("http://proxy.corp:8080/", vec![proxy("proxy.corp", 8080)]),
            ("proxy.corp", vec![proxy("proxy.corp", 80)]),
            ("[::1]:3128 [fe80::1]", vec![proxy("::1", 3128), proxy("fe80::1", 80)]),
            ("DIRECT", vec![]),
            ("a:0;b:70000;:80;", vec![]),
        ] {
            assert_eq!(listed(list), proxies, "{list}");
        }
    }

    #[test]
    fn addresses_set_to_go_without_the_proxy_do() {
        assert!(goes_without("intranet", "<local>"));
        assert!(!goes_without("intra.net", "<local>"));
        assert!(goes_without("Relay.Example", "*.example"));
        assert!(goes_without("10.1.2.3", "192.168.*;10.*"));
        assert!(goes_without("relay.example", "https://relay.example"));
        assert!(goes_without("a.b.c", "a*c"));
        assert!(!goes_without("relay.example", "other.example, *.corp"));
        assert!(!goes_without("relay.example", ""));
    }

    #[cfg(windows)]
    #[test]
    fn windows_says_which_proxy_it_uses() {
        // Whatever this computer is set to, it answers.
        let started = std::time::Instant::now();
        let found = proxies_for("https://relay.example.com/").unwrap();
        println!("{} proxies, in {:?}", found.len(), started.elapsed());
    }

    #[cfg(windows)]
    #[test]
    fn signing_in_starts_as_the_person_and_answers_a_challenge() {
        let mut ntlm = SignIn::new(Scheme::Ntlm, "proxy.example").unwrap();
        let hello = ntlm.answer(None).unwrap();
        assert!(hello.starts_with(b"NTLMSSP\0\x01"), "{hello:?}");
        assert!(ntlm.answer(Some(b"not a challenge")).is_err());

        for scheme in [Scheme::Negotiate, Scheme::Ntlm] {
            let mut person = SignIn::new(scheme, "localhost").unwrap();
            assert!(!person.answer(None).unwrap().is_empty(), "{scheme:?}");
        }
    }
}
