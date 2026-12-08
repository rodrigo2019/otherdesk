//! HTTPS GET through WinHTTP: Windows' own proxy settings (the PAC script
//! or WPAD included) and its certificate store, with nothing to bundle.

#![allow(unsafe_code)]

use std::ffi::c_void;

use windows::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_FLAG_SECURE,
    WINHTTP_INTERNET_SCHEME_HTTPS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, w};

use crate::http::Timeouts;
use crate::{PlatformError, Result};

/// A WinHTTP handle, closed when dropped.
struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void, what: &str) -> Result<Self> {
        if raw.is_null() { Err(last_error(what)) } else { Ok(Handle(raw)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle WinHTTP gave us, closed once.
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn last_error(what: &str) -> PlatformError {
    PlatformError::Os(format!("{what}: {}", windows::core::Error::from_thread().message()))
}

fn os(what: &str, e: windows::core::Error) -> PlatformError {
    PlatformError::Os(format!("{what}: {}", e.message()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub(crate) fn get(
    url: &str,
    headers: &[(&str, &str)],
    timeouts: Timeouts,
    body: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<u16> {
    // The host and the path, split by WinHTTP itself.
    let url_w: Vec<u16> = url.encode_utf16().collect();
    let mut parts = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        dwHostNameLength: u32::MAX,
        dwUrlPathLength: u32::MAX,
        dwExtraInfoLength: u32::MAX,
        ..Default::default()
    };
    // SAFETY: the components point into `url_w`, which outlives them.
    unsafe { WinHttpCrackUrl(&url_w, 0, &mut parts) }.map_err(|e| os("reading the address", e))?;
    if parts.nScheme != WINHTTP_INTERNET_SCHEME_HTTPS {
        return Err(PlatformError::Os(format!("{url} isn't an https:// address")));
    }
    // SAFETY: (pointer, length) pairs WinHTTP set inside `url_w`.
    let slice = |p: windows::core::PWSTR, n: u32| unsafe { std::slice::from_raw_parts(p.0, n as usize) };
    let host = String::from_utf16_lossy(slice(parts.lpszHostName, parts.dwHostNameLength));
    let mut path = String::from_utf16_lossy(slice(parts.lpszUrlPath, parts.dwUrlPathLength));
    path.push_str(&String::from_utf16_lossy(slice(parts.lpszExtraInfo, parts.dwExtraInfoLength)));
    if path.is_empty() {
        path.push('/');
    }
    let (host, path) = (wide(&host), wide(&path));
    let ms = |d: std::time::Duration| i32::try_from(d.as_millis()).unwrap_or(i32::MAX);

    // SAFETY: every string is NUL-terminated and outlives the calls that
    // read it; every handle is closed by `Handle`, the request before the
    // connection before the session (reverse order of declaration).
    unsafe {
        let session = Handle::new(
            WinHttpOpen(w!("Otherdesk"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0),
            "opening WinHTTP",
        )?;
        WinHttpSetTimeouts(session.0, ms(timeouts.connect), ms(timeouts.connect), ms(timeouts.read), ms(timeouts.read))
            .map_err(|e| os("setting timeouts", e))?;
        let connection = Handle::new(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), parts.nPort, 0), "connecting")?;
        let request = Handle::new(
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                PCWSTR(path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "opening the request",
        )?;
        for (name, value) in headers {
            let line: Vec<u16> = format!("{name}: {value}").encode_utf16().collect();
            WinHttpAddRequestHeaders(request.0, &line, WINHTTP_ADDREQ_FLAG_ADD)
                .map_err(|e| os("adding a header", e))?;
        }
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(|e| os(&format!("asking {url}"), e))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| os(&format!("asking {url}"), e))?;

        let mut status = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
        .map_err(|e| os("reading the answer", e))?;
        let status = u16::try_from(status).unwrap_or(0);
        if !(200..300).contains(&status) {
            return Ok(status);
        }

        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0u32;
            WinHttpReadData(request.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read)
                .map_err(|e| os(&format!("reading {url}"), e))?;
            if read == 0 {
                break;
            }
            body(&buf[..read as usize])?;
        }
        Ok(status)
    }
}
