//! Fetching from the web over HTTPS, the way the OS itself does: its proxy
//! settings and its trusted certificates. Only GET, which is all updates
//! need.

use std::time::Duration;

#[cfg(not(windows))]
use crate::PlatformError;
use crate::Result;

/// How long to wait for a connection, and for each piece of the answer.
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub connect: Duration,
    pub read: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts { connect: Duration::from_secs(15), read: Duration::from_secs(30) }
    }
}

/// GETs the `https://` address `url` with `headers`, following redirects
/// (never from HTTPS down to HTTP), and answers the status. The body goes
/// to `body` piece by piece, only when the status is 2xx; an error from
/// `body` stops the transfer and is returned.
pub fn get(
    url: &str,
    headers: &[(&str, &str)],
    timeouts: Timeouts,
    body: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<u16> {
    #[cfg(windows)]
    return crate::win32::http::get(url, headers, timeouts, body);
    #[cfg(not(windows))]
    {
        let _ = (url, headers, timeouts, body);
        Err(PlatformError::Unsupported)
    }
}
