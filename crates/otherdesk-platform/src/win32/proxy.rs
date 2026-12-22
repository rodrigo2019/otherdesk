//! The person's proxy settings through WinHTTP, and signing in to the proxy
//! through SSPI, with the account they are signed in to Windows with.

#![allow(unsafe_code)]

use std::ffi::c_void;

use windows::Win32::Foundation::{
    GlobalFree, HGLOBAL, SEC_E_OK, SEC_I_COMPLETE_AND_CONTINUE, SEC_I_COMPLETE_NEEDED, SEC_I_CONTINUE_NEEDED,
};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A,
    WINHTTP_AUTOPROXY_AUTO_DETECT, WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS,
    WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO, WinHttpCloseHandle,
    WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl, WinHttpOpen,
};
use windows::Win32::Security::Authentication::Identity::{
    AcquireCredentialsHandleW, CompleteAuthToken, DeleteSecurityContext, FreeContextBuffer, FreeCredentialsHandle,
    ISC_REQ_ALLOCATE_MEMORY, ISC_REQ_CONNECTION, InitializeSecurityContextW, SECBUFFER_TOKEN, SECBUFFER_VERSION,
    SECPKG_CRED_OUTBOUND, SECURITY_NATIVE_DREP, SecBuffer, SecBufferDesc,
};
use windows::Win32::Security::Credentials::SecHandle;
use windows::Win32::System::Rpc::{SEC_WINNT_AUTH_IDENTITY_UNICODE, SEC_WINNT_AUTH_IDENTITY_W};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use crate::proxy::{Proxy, Scheme, goes_without, listed};
use crate::{PlatformError, Result};

/// WinHTTP's session, closed when dropped.
struct Session(*mut c_void);

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: a handle WinHTTP gave us, closed once.
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Takes a string WinHTTP allocated for us, and frees it.
fn taken(text: PWSTR) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: NUL-terminated and ours to free, once, as WinHTTP says.
    let said = unsafe {
        let said = String::from_utf16_lossy(text.as_wide());
        let _ = GlobalFree(Some(HGLOBAL(text.0.cast())));
        said
    };
    Some(said.trim().to_owned()).filter(|t| !t.is_empty())
}

pub(crate) fn proxies_for(url: &str) -> Result<Vec<Proxy>> {
    let mut set = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // SAFETY: fills in `set`, whose strings are taken below.
    unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut set) }
        .map_err(|e| PlatformError::Os(format!("reading the proxy settings: {}", e.message())))?;
    let (script, fixed, without) = (taken(set.lpszAutoConfigUrl), taken(set.lpszProxy), taken(set.lpszProxyBypass));

    // As Windows does: the script, or the one it finds, and the fixed proxy
    // when neither says.
    if (script.is_some() || set.fAutoDetect.as_bool())
        && let Some(proxies) = by_script(url, script.as_deref(), set.fAutoDetect.as_bool())
    {
        return Ok(proxies);
    }
    let host = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = host.split(['/', '?']).next().unwrap_or(host);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(v6),
        None => host.split(':').next().unwrap_or(host),
    };
    match fixed {
        Some(fixed) if !without.is_some_and(|list| goes_without(host, &list)) => Ok(listed(&fixed)),
        _ => Ok(Vec::new()),
    }
}

/// What the setup script at `script`, or else the one the network names,
/// answers for `url`: `None` when there is no script to ask.
fn by_script(url: &str, script: Option<&str>, detect: bool) -> Option<Vec<Proxy>> {
    let (url, script) = (wide(url), script.map(wide));
    // SAFETY: every string is NUL-terminated and outlives the calls that
    // read it; the ones in `info` are taken.
    unsafe {
        let session = WinHttpOpen(w!("Otherdesk"), WINHTTP_ACCESS_TYPE_NO_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
        if session.is_null() {
            return None;
        }
        let session = Session(session);
        let ask = |options: &mut WINHTTP_AUTOPROXY_OPTIONS| {
            let mut info = WINHTTP_PROXY_INFO::default();
            WinHttpGetProxyForUrl(session.0, PCWSTR(url.as_ptr()), options, &mut info).ok()?;
            let proxies = taken(info.lpszProxy);
            taken(info.lpszProxyBypass);
            Some(match proxies {
                Some(list) if info.dwAccessType != WINHTTP_ACCESS_TYPE_NO_PROXY => listed(&list),
                _ => Vec::new(),
            })
        };
        // The one the person or their company chose comes first: finding one
        // on the network can take seconds, to find none.
        if let Some(script) = &script {
            let answer = ask(&mut WINHTTP_AUTOPROXY_OPTIONS {
                dwFlags: WINHTTP_AUTOPROXY_CONFIG_URL,
                lpszAutoConfigUrl: PCWSTR(script.as_ptr()),
                fAutoLogonIfChallenged: BOOL(1),
                ..Default::default()
            });
            if answer.is_some() {
                return answer;
            }
        }
        if !detect {
            return None;
        }
        ask(&mut WINHTTP_AUTOPROXY_OPTIONS {
            dwFlags: WINHTTP_AUTOPROXY_AUTO_DETECT,
            dwAutoDetectFlags: WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A,
            fAutoLogonIfChallenged: BOOL(1),
            ..Default::default()
        })
    }
}

pub(crate) struct SignIn {
    person: SecHandle,
    /// Once it has begun.
    context: Option<SecHandle>,
    /// Who it is for: `HTTP/proxy.example`.
    to: Vec<u16>,
}

impl SignIn {
    /// As `person` (name, domain, password), or as the account this runs as.
    pub fn new(scheme: Scheme, host: &str, person: Option<[&str; 3]>) -> Result<SignIn> {
        let package = wide(scheme.name());
        let mut named = person.map(|words| words.map(wide));
        let identity = named.as_mut().map(|[user, domain, password]| SEC_WINNT_AUTH_IDENTITY_W {
            User: user.as_mut_ptr(),
            UserLength: user.len() as u32 - 1,
            Domain: domain.as_mut_ptr(),
            DomainLength: domain.len() as u32 - 1,
            Password: password.as_mut_ptr(),
            PasswordLength: password.len() as u32 - 1,
            Flags: SEC_WINNT_AUTH_IDENTITY_UNICODE,
        });
        let mut person = SecHandle::default();
        // SAFETY: no identity given means the account this runs as, and one
        // given outlives the call;
        // `person` is freed when dropped.
        unsafe {
            AcquireCredentialsHandleW(
                PCWSTR::null(),
                PCWSTR(package.as_ptr()),
                SECPKG_CRED_OUTBOUND,
                None,
                identity.as_ref().map(|i| std::ptr::from_ref(i).cast()),
                None,
                None,
                &mut person,
                None,
            )
        }
        .map_err(|e| PlatformError::Os(format!("using the Windows sign-in: {}", e.message())))?;
        Ok(SignIn { person, context: None, to: wide(&format!("HTTP/{host}")) })
    }

    pub fn answer(&mut self, challenge: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut said = challenge.unwrap_or_default().to_vec();
        let mut theirs =
            SecBuffer { cbBuffer: said.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: said.as_mut_ptr().cast() };
        let theirs = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut theirs };
        let mut ours = SecBuffer { cbBuffer: 0, BufferType: SECBUFFER_TOKEN, pvBuffer: std::ptr::null_mut() };
        let mut answer = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut ours };
        let before = self.context;
        let mut after = before.unwrap_or_default();
        let mut attributes = 0;
        // SAFETY: the buffers outlive the call; Windows allocates the answer
        // (ISC_REQ_ALLOCATE_MEMORY), which is copied and freed here; the
        // context is deleted when dropped.
        unsafe {
            let status = InitializeSecurityContextW(
                Some(&self.person),
                before.as_ref().map(|c| c as *const _),
                Some(self.to.as_ptr()),
                ISC_REQ_ALLOCATE_MEMORY | ISC_REQ_CONNECTION,
                0,
                SECURITY_NATIVE_DREP,
                challenge.is_some().then_some(&theirs as *const _),
                0,
                Some(&mut after),
                Some(&mut answer),
                &mut attributes,
                None,
            );
            let goes_on =
                [SEC_E_OK, SEC_I_CONTINUE_NEEDED, SEC_I_COMPLETE_NEEDED, SEC_I_COMPLETE_AND_CONTINUE].contains(&status);
            if goes_on {
                self.context = Some(after);
            }
            if status == SEC_I_COMPLETE_NEEDED || status == SEC_I_COMPLETE_AND_CONTINUE {
                let _ = CompleteAuthToken(&after, &answer);
            }
            let token = if ours.pvBuffer.is_null() {
                Vec::new()
            } else {
                let token = std::slice::from_raw_parts(ours.pvBuffer.cast::<u8>(), ours.cbBuffer as usize).to_vec();
                let _ = FreeContextBuffer(ours.pvBuffer);
                token
            };
            if goes_on {
                Ok(token)
            } else {
                Err(PlatformError::Os(format!("{} ({:#010x})", status.message().trim_end(), status.0)))
            }
        }
    }
}

impl Drop for SignIn {
    fn drop(&mut self) {
        // SAFETY: handles Windows gave us, each let go of once.
        unsafe {
            if let Some(context) = &self.context {
                let _ = DeleteSecurityContext(context);
            }
            let _ = FreeCredentialsHandle(&self.person);
        }
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Security::Authentication::Identity::{
        ASC_REQ_ALLOCATE_MEMORY, ASC_REQ_CONNECTION, AcceptSecurityContext, SECPKG_CRED_INBOUND,
    };

    use super::*;

    /// What a server on this computer asks whoever says `hello`.
    fn challenge(scheme: Scheme, hello: &[u8]) -> Vec<u8> {
        let package = wide(scheme.name());
        let mut hello = hello.to_vec();
        let mut theirs = SecBuffer {
            cbBuffer: hello.len() as u32,
            BufferType: SECBUFFER_TOKEN,
            pvBuffer: hello.as_mut_ptr().cast(),
        };
        let theirs = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut theirs };
        let mut ours = SecBuffer { cbBuffer: 0, BufferType: SECBUFFER_TOKEN, pvBuffer: std::ptr::null_mut() };
        let mut answer = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut ours };
        let (mut server, mut context, mut attributes) = (SecHandle::default(), SecHandle::default(), 0);
        // SAFETY: the buffers outlive the calls; everything Windows gives is
        // let go of once.
        unsafe {
            AcquireCredentialsHandleW(
                PCWSTR::null(),
                PCWSTR(package.as_ptr()),
                SECPKG_CRED_INBOUND,
                None,
                None,
                None,
                None,
                &mut server,
                None,
            )
            .unwrap();
            let status = AcceptSecurityContext(
                Some(&server),
                None,
                Some(&theirs),
                ASC_REQ_ALLOCATE_MEMORY | ASC_REQ_CONNECTION,
                SECURITY_NATIVE_DREP,
                Some(&mut context),
                Some(&mut answer),
                &mut attributes,
                None,
            );
            assert_eq!(status, SEC_I_CONTINUE_NEEDED);
            let said = std::slice::from_raw_parts(ours.pvBuffer.cast::<u8>(), ours.cbBuffer as usize).to_vec();
            let _ = FreeContextBuffer(ours.pvBuffer);
            let _ = DeleteSecurityContext(&context);
            let _ = FreeCredentialsHandle(&server);
            said
        }
    }

    #[test]
    fn it_answers_what_a_windows_server_asks() {
        for scheme in [Scheme::Ntlm, Scheme::Negotiate] {
            let mut person = SignIn::new(scheme, "proxy.example", Some(["ana", "CORP", "made up"])).unwrap();
            let hello = person.answer(None).unwrap();
            let asked = challenge(scheme, &hello);
            let answer = person.answer(Some(&asked)).unwrap();
            assert!(!answer.is_empty());
            if scheme == Scheme::Ntlm {
                assert!(answer.starts_with(b"NTLMSSP\0\x03"));
            }
        }
    }
}
