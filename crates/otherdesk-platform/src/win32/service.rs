//! The Otherdesk service: installed once (one UAC prompt), it starts with
//! Windows and keeps a screen host running as SYSTEM on the computer's own
//! screen, also when nobody is signed in. That copy shows the lock and
//! sign-in screens and UAC prompts, takes input on them, and can press
//! Ctrl+Alt+Del, which only a service may.
//!
//! The service itself runs in session 0, which has no screen: it starts
//! the host in the console's session, starts it again when that changes
//! (someone else signs in) or the host ends, and presses Ctrl+Alt+Del when
//! the host asks. The session of someone else than the person it was
//! installed for isn't shown while they use it ([`person`]).

#![allow(unsafe_code)]

use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{
    ERROR_CANCELLED, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary, TokenSessionId,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW, SC_ACTION, SC_ACTION_RESTART,
    SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL,
    SERVICE_FAILURE_ACTIONSW, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessAsUserW, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, OpenProcessToken, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, SetEvent,
    TerminateProcess, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};
use windows::core::{PCWSTR, PWSTR, s, w};

use super::session::{Owned, SAS_EVENT, is_elevated};
use crate::{PlatformError, Result};

mod folder;
mod launch;
mod person;

pub(crate) use launch::{Started, path_of, start_held};

const NAME: PCWSTR = w!("Otherdesk");
/// Its firewall rule: the screen host's port, for the installed program.
const FIREWALL_RULE: &str = "Otherdesk screen host";
/// Lets services press Ctrl+Alt+Del: a bit field, 1 for services, 2 for
/// accessibility programs.
const SAS_POLICY_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const SAS_POLICY_VALUE: &str = "SoftwareSASGeneration";
/// In the service's folder: what the Ctrl+Alt+Del policy was before
/// installing changed it.
const SAS_MARKER: &str = "ctrl-alt-del-allowed";
/// Logs past this size start over.
const LOG_MOST: u64 = 1 << 20;

fn os(what: &str, e: windows::core::Error) -> PlatformError {
    PlatformError::Os(format!("{what}: {}", e.message()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Where the service's program is installed: out of reach of anyone but
/// administrators, since Windows runs it as SYSTEM.
pub(crate) fn installed_exe() -> PathBuf {
    let base = std::env::var_os("ProgramFiles").map_or_else(|| PathBuf::from(r"C:\Program Files"), PathBuf::from);
    base.join("Otherdesk").join("otherdesk.exe")
}

/// Where the service and the screen host write what happens.
pub(crate) fn log_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    base.join("Otherdesk")
}

/// [`log_dir`], once it is known that only administrators and SYSTEM can
/// change what's in it: what they write goes nowhere else.
pub(crate) fn protected_log_dir() -> Result<PathBuf> {
    static KNOWN: Mutex<Protected> = Mutex::new(Protected::Unknown);
    protected(&KNOWN, log_dir)
}

/// Where setups are kept that run as SYSTEM: in the folder the service's
/// program is in, which only administrators can change.
pub(crate) fn protected_updates_dir() -> Result<PathBuf> {
    static KNOWN: Mutex<Protected> = Mutex::new(Protected::Unknown);
    protected(&KNOWN, || installed_exe().with_file_name("updates"))
}

/// What this program knows of a folder it wants protected.
enum Protected {
    Unknown,
    Ready(PathBuf),
    /// It couldn't be, at that time, for that reason.
    Failed(Instant, String),
}

/// After failing to protect a folder, which takes a while when someone
/// holds it: every line of the log asks.
const PROTECT_AGAIN: Duration = Duration::from_secs(60);

fn protected(known: &Mutex<Protected>, dir: impl Fn() -> PathBuf) -> Result<PathBuf> {
    if !is_elevated() {
        return Err(PlatformError::Os("only an administrator may".into()));
    }
    let mut known = known.lock().unwrap_or_else(|e| e.into_inner());
    match &*known {
        Protected::Ready(dir) => return Ok(dir.clone()),
        Protected::Failed(at, why) if at.elapsed() < PROTECT_AGAIN => return Err(PlatformError::Os(why.clone())),
        _ => {}
    }
    let dir = dir();
    let tried = folder::protect(&dir);
    *known = match &tried {
        Ok(()) => Protected::Ready(dir.clone()),
        Err(e) => Protected::Failed(Instant::now(), e.to_string()),
    };
    tried.map(|()| dir)
}

fn log(line: &str) {
    let Ok(dir) = protected_log_dir() else { return };
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("service.log")) {
        let _ = writeln!(f, "[{secs}] {line}");
    }
}

/// Starts a log over once it is too big.
fn trim_log(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_MOST) {
        let _ = std::fs::remove_file(path);
    }
}

struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: a handle this owns.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> Result<Sc> {
    // SAFETY: the local computer's service manager.
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.map(Sc).map_err(|e| os("opening the services", e))
}

fn open_service(access: u32) -> Option<Sc> {
    let manager = manager(SC_MANAGER_CONNECT).ok()?;
    // SAFETY: a constant name.
    unsafe { OpenServiceW(manager.0, NAME, access) }.ok().map(Sc)
}

/// Whether the service is installed.
pub(crate) fn installed() -> bool {
    open_service(SERVICE_QUERY_STATUS).is_some()
}

/// Whether the service is installed and running.
pub(crate) fn running() -> bool {
    let Some(service) = open_service(SERVICE_QUERY_STATUS) else { return false };
    let mut status = SERVICE_STATUS::default();
    // SAFETY: a handle this owns and somewhere to write.
    unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() && status.dwCurrentState == SERVICE_RUNNING
}

/// Stops the service, waiting a while for it to.
fn stop(service: &Sc) {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: a handle this owns and somewhere to write.
    unsafe {
        let _ = ControlService(service.0, SERVICE_CONTROL_STOP, &mut status);
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            if QueryServiceStatus(service.0, &mut status).is_err() || status.dwCurrentState == SERVICE_STOPPED {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Installs (or updates) the service, with this program and `home`, the
/// folder of the person installing it, whose identity and paired
/// computers the screen host uses; then starts it. Needs administrator.
pub(crate) fn install(home: &Path) -> Result<()> {
    let result = try_install(home);
    match &result {
        Ok(()) => log(&format!("installed, for {}", home.display())),
        Err(e) => log(&format!("installing failed: {e}")),
    }
    result
}

fn try_install(home: &Path) -> Result<()> {
    let exe = installed_exe();
    let me = std::env::current_exe().map_err(|e| PlatformError::Os(format!("finding this program: {e}")))?;
    let manager = manager(SC_MANAGER_ALL_ACCESS)?;
    // SAFETY: a constant name.
    let existing = unsafe { OpenServiceW(manager.0, NAME, SERVICE_ALL_ACCESS) }.ok().map(Sc);
    if let Some(service) = &existing {
        stop(service);
    }
    if !same_file(&me, &exe) {
        if let Some(dir) = exe.parent() {
            std::fs::create_dir_all(dir).map_err(|e| PlatformError::Os(format!("making {}: {e}", dir.display())))?;
        }
        // The old screen host may take a moment to let go of it.
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            match std::fs::copy(&me, &exe) {
                Ok(_) => break,
                Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(300)),
                Err(e) => return Err(PlatformError::Os(format!("copying to {}: {e}", exe.display()))),
            }
        }
    }
    let command = wide(&format!("\"{}\" service run --home \"{}\"", exe.display(), home.display()));
    let display = w!("Otherdesk");
    // SAFETY: zero-terminated strings that outlive the calls, and a handle
    // this owns.
    let service = unsafe {
        match existing {
            Some(service) => {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(command.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    display,
                )
                .map_err(|e| os("updating the service", e))?;
                service
            }
            None => CreateServiceW(
                manager.0,
                NAME,
                display,
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(command.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
            .map(Sc)
            .map_err(|e| os("installing the service", e))?,
        }
    };
    let mut description = wide(
        "Shows this computer's screen to paired computers even when it is locked or nobody is signed in, \
         and lets them use it there.",
    );
    // Started again if it ever stops on its own.
    let mut actions = [
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 2_000 },
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 },
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30_000 },
    ];
    // SAFETY: structures pointing at buffers that outlive the calls.
    unsafe {
        let info = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(description.as_mut_ptr()) };
        let _ = ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, Some((&raw const info).cast()));
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 60 * 60,
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
            ..Default::default()
        };
        let _ = ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some((&raw const failure).cast()));
    }
    allow_through_firewall(&exe);
    allow_ctrl_alt_del();
    // SAFETY: a handle this owns.
    unsafe { StartServiceW(service.0, None) }.map_err(|e| os("starting the service", e))?;
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Runs a command, quietly: a failure is logged, not fatal.
fn quietly(program: &str, args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    match Command::new(program).args(args).creation_flags(CREATE_NO_WINDOW.0).output() {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            log(&format!("{program} {args:?}: {}", String::from_utf8_lossy(&out.stdout).trim()));
            false
        }
        Err(e) => {
            log(&format!("{program}: {e}"));
            false
        }
    }
}

fn allow_through_firewall(exe: &Path) {
    let name = format!("name={FIREWALL_RULE}");
    quietly("netsh", &["advfirewall", "firewall", "delete", "rule", &name]);
    let program = format!("program={}", exe.display());
    let port = format!("localport={}", otherdesk_proto::SCREEN_PORT);
    quietly(
        "netsh",
        &[
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &name,
            "dir=in",
            "action=allow",
            "protocol=TCP",
            &port,
            &program,
            "enable=yes",
        ],
    );
}

/// The Ctrl+Alt+Del policy's value, if set.
fn sas_policy() -> Option<u32> {
    let out = Command::new("reg").args(["query", SAS_POLICY_KEY, "/v", SAS_POLICY_VALUE]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    // "    SoftwareSASGeneration    REG_DWORD    0x1"
    let text = String::from_utf8_lossy(&out.stdout);
    let hex = text.lines().find(|l| l.contains(SAS_POLICY_VALUE))?.split_whitespace().last()?.strip_prefix("0x")?;
    u32::from_str_radix(hex, 16).ok()
}

/// Lets services press Ctrl+Alt+Del, unless already allowed; what was
/// there before is noted, to put back on uninstalling.
fn allow_ctrl_alt_del() {
    let before = sas_policy();
    if before.is_some_and(|v| v & 1 != 0) {
        return;
    }
    let value = (before.unwrap_or(0) | 1).to_string();
    if quietly("reg", &["add", SAS_POLICY_KEY, "/v", SAS_POLICY_VALUE, "/t", "REG_DWORD", "/d", &value, "/f"]) {
        let was = before.map_or_else(|| "none".to_owned(), |v| v.to_string());
        if let Ok(dir) = protected_log_dir() {
            let _ = std::fs::write(dir.join(SAS_MARKER), was);
        }
    }
}

/// Puts the Ctrl+Alt+Del policy back as it was before installing, if
/// installing changed it.
fn restore_ctrl_alt_del() {
    let Ok(marker) = protected_log_dir().map(|d| d.join(SAS_MARKER)) else { return };
    let Ok(was) = std::fs::read_to_string(&marker) else { return };
    let restored = match was.trim().parse::<u32>() {
        Ok(v) => quietly(
            "reg",
            &["add", SAS_POLICY_KEY, "/v", SAS_POLICY_VALUE, "/t", "REG_DWORD", "/d", &v.to_string(), "/f"],
        ),
        Err(_) => quietly("reg", &["delete", SAS_POLICY_KEY, "/v", SAS_POLICY_VALUE, "/f"]),
    };
    if restored {
        let _ = std::fs::remove_file(marker);
    }
}

/// Stops and removes the service, its firewall rule, the Ctrl+Alt+Del
/// policy it set and its program. Needs administrator.
pub(crate) fn uninstall() -> Result<()> {
    if let Some(service) = open_service(SERVICE_ALL_ACCESS) {
        stop(&service);
        // SAFETY: a handle this owns.
        unsafe { DeleteService(service.0) }.map_err(|e| os("removing the service", e))?;
    }
    quietly("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={FIREWALL_RULE}")]);
    restore_ctrl_alt_del();
    // Not while it is the program running this.
    let exe = installed_exe();
    if !std::env::current_exe().is_ok_and(|me| same_file(&me, &exe)) {
        let _ = std::fs::remove_file(&exe);
        if let Some(dir) = exe.parent() {
            let _ = std::fs::remove_dir_all(dir.join("updates"));
            let _ = std::fs::remove_dir(dir);
        }
    }
    log("uninstalled");
    Ok(())
}

/// Runs `exe` with `args` as administrator, after Windows' UAC prompt,
/// and waits for it: its exit code.
pub(crate) fn run_elevated(exe: &Path, args: &str) -> Result<u32> {
    let file = wide(&exe.display().to_string());
    let params = wide(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: strings that outlive the call; the process handle is closed
    // here.
    unsafe {
        // The shell asks for COM on the calling thread.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        if let Err(e) = ShellExecuteExW(&mut info) {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Err(PlatformError::Os("not allowed".into()));
            }
            return Err(os(&format!("starting {}", exe.display()), e));
        }
        let process = Owned(info.hProcess);
        WaitForSingleObject(process.0, INFINITE);
        let mut code = 0;
        GetExitCodeProcess(process.0, &mut code).map_err(|e| os("waiting for it", e))?;
        Ok(code)
    }
}

/// Starts `exe` with `args` as Explorer would, without waiting: Windows
/// asks the person first when the program needs administrator.
pub(crate) fn start(exe: &Path, args: &str) -> Result<Started> {
    let file = wide(&exe.display().to_string());
    let params = wide(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: strings that outlive the call; the process handle is closed
    // when dropped.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        ShellExecuteExW(&mut info).map_err(|e| {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                PlatformError::Os("not allowed".into())
            } else {
                os(&format!("starting {}", exe.display()), e)
            }
        })?;
    }
    Ok(Started(Owned(info.hProcess)))
}

/// Starts `exe` with `args` as the person signed in on the computer's
/// screen, in their session, with their environment: for the service and
/// its screen host (SYSTEM), which alone may. Fails when nobody is.
pub(crate) fn start_for_signed_in_user(exe: &Path, args: &str) -> Result<()> {
    let mut line = wide(&format!("\"{}\" {args}", exe.display()));
    let mut desktop = wide("winsta0\\default");
    // SAFETY: a token and an environment block owned here, freed before
    // returning; strings that outlive the calls.
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == u32::MAX {
            return Err(PlatformError::Os("nobody is on the computer's screen".into()));
        }
        let mut token = HANDLE::default();
        WTSQueryUserToken(session, &mut token).map_err(|e| os("finding who is signed in", e))?;
        let token = Owned(token);
        let mut environment: *mut core::ffi::c_void = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut environment, Some(token.0), false)
            .map_err(|e| os("reading their environment", e))?;
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        let started = CreateProcessAsUserW(
            Some(token.0),
            PCWSTR::null(),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT,
            Some(environment.cast_const()),
            PCWSTR::null(),
            &startup,
            &mut process,
        );
        let _ = DestroyEnvironmentBlock(environment);
        started.map_err(|e| os(&format!("starting {}", exe.display()), e))?;
        drop(Owned(process.hThread));
        drop(Owned(process.hProcess));
        Ok(())
    }
}

// --- Running as the service ---

static HOME: OnceLock<PathBuf> = OnceLock::new();
/// The event that stops the service, as a raw handle.
static STOP: AtomicIsize = AtomicIsize::new(0);
/// The event set when someone signs in or out, locks or unlocks.
static SESSIONS: AtomicIsize = AtomicIsize::new(0);
static STATUS: AtomicIsize = AtomicIsize::new(0);

/// Runs as the service Windows starts (`otherdesk service run`): returns
/// when it is stopped. Fails when not started by Windows.
pub(crate) fn run(home: PathBuf) -> Result<()> {
    let _ = HOME.set(home);
    let mut name = wide("Otherdesk");
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: a table ending in an empty entry, alive until this returns.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .map_err(|e| os("only Windows starts the service (`otherdesk service install`)", e))
}

fn set_status(state: SERVICE_STATUS_CURRENT_STATE) {
    let handle = SERVICE_STATUS_HANDLE(STATUS.load(Ordering::SeqCst) as *mut _);
    if handle.is_invalid() {
        return;
    }
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWaitHint: 10_000,
        ..Default::default()
    };
    // SAFETY: the handle Windows gave this service.
    let _ = unsafe { SetServiceStatus(handle, &status) };
}

/// Sets one of the events made in `service_main`, while it runs.
fn set_event(event: &AtomicIsize) {
    let event = HANDLE(event.load(Ordering::SeqCst) as *mut _);
    if !event.is_invalid() {
        // SAFETY: an event `service_main` made, alive while it is in there.
        let _ = unsafe { SetEvent(event) };
    }
}

unsafe extern "system" fn handler(
    control: u32,
    _kind: u32,
    _data: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            set_status(SERVICE_STOP_PENDING);
            set_event(&STOP);
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            set_event(&SESSIONS);
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        // ERROR_CALL_NOT_IMPLEMENTED
        _ => 120,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    // SAFETY: a constant name and a handler that lives as long as the program.
    let Ok(status) = (unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(handler), None) }) else {
        log("could not register with Windows");
        return;
    };
    STATUS.store(status.0 as isize, Ordering::SeqCst);
    set_status(SERVICE_START_PENDING);
    let Some(home) = HOME.get().cloned() else { return };
    // SAFETY: events owned by this function, closed when it returns.
    let events = unsafe {
        (
            CreateEventW(None, true, false, PCWSTR::null()).map(Owned),
            // Auto-reset: one press each time the host sets it.
            CreateEventW(None, false, false, SAS_EVENT).map(Owned),
            CreateEventW(None, false, false, PCWSTR::null()).map(Owned),
        )
    };
    let (Ok(stop), sas, Ok(sessions)) = events else {
        log("could not make its events");
        set_status(SERVICE_STOPPED);
        return;
    };
    if let Err(e) = &sas {
        log(&format!("Ctrl+Alt+Del won't work: {}", e.message()));
    }
    STOP.store(stop.0.0 as isize, Ordering::SeqCst);
    SESSIONS.store(sessions.0.0 as isize, Ordering::SeqCst);
    set_status(SERVICE_RUNNING);
    log("started");
    keep_host(&home, &stop, &sessions, sas.as_ref().ok());
    SESSIONS.store(0, Ordering::SeqCst);
    STOP.store(0, Ordering::SeqCst);
    log("stopped");
    set_status(SERVICE_STOPPED);
}

/// The screen host running, and where.
struct Host {
    process: Owned,
    session: u32,
    started: Instant,
}

impl Host {
    fn end(self) {
        // SAFETY: a process handle this owns.
        unsafe {
            let _ = TerminateProcess(self.process.0, 0);
            WaitForSingleObject(self.process.0, 5_000);
        }
    }
}

/// Keeps a screen host on the console's session until `stop` is set,
/// while that session may be shown ([`person::may_show`]), pressing
/// Ctrl+Alt+Del whenever it sets `sas`. `sessions` is set when someone
/// signs in or out, locks or unlocks.
fn keep_host(home: &Path, stop: &Owned, sessions: &Owned, sas: Option<&Owned>) {
    let owner = person::whose(home);
    if owner.is_none() {
        log(&format!("{} is in nobody's folder: anyone's screen is shown", home.display()));
    }
    // Left on by a service that ended without its goodbyes.
    // SAFETY: a plain call.
    put_monitors_back(unsafe { WTSGetActiveConsoleSessionId() });
    let mut hidden = false;
    let mut host: Option<Host> = None;
    // A host that ends right away is started again less and less often.
    let mut wait = Duration::from_secs(1);
    let mut next_start = Instant::now();
    loop {
        // SAFETY: a plain call.
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        if host.as_ref().is_some_and(|h| h.session != console) {
            log(&format!("the console moved to session {console}"));
            end_host(host.take().expect("checked"));
        }
        let shown = person::may_show(owner.as_deref(), &person::on_screen(console));
        if console != u32::MAX && shown == Some(hidden) {
            hidden = !hidden;
            // At once: writing it down comes after.
            if hidden && let Some(h) = host.take() {
                end_host(h);
            }
            log(if hidden {
                "someone else is using the computer: their screen isn't shown"
            } else {
                "the screen can be shown again"
            });
        }
        if host.is_none() && !hidden && console != u32::MAX && Instant::now() >= next_start {
            match start_host(home, console) {
                Ok(h) => {
                    log(&format!("screen host started in session {console}"));
                    host = Some(h);
                }
                Err(e) => {
                    log(&format!("could not start the screen host: {e}"));
                    next_start = Instant::now() + wait;
                    wait = (wait * 2).min(Duration::from_secs(30));
                }
            }
        }
        let mut handles = vec![stop.0, sessions.0];
        handles.extend(sas.map(|s| s.0));
        let sas_at = sas.map(|_| 2);
        let host_at = handles.len();
        handles.extend(host.as_ref().map(|h| h.process.0));
        // SAFETY: handles owned by this function or `host`, open throughout.
        let woke = unsafe { WaitForMultipleObjects(&handles, false, 1_000) };
        if woke == WAIT_TIMEOUT {
            continue;
        }
        let i = woke.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
        if i == 0 {
            break;
        } else if i == 1 {
            // Someone signed in or out, locked or unlocked: look again.
        } else if Some(i) == sas_at {
            press_ctrl_alt_del();
        } else if i == host_at
            && let Some(h) = host.take()
        {
            let mut code = 0;
            // SAFETY: a process handle `h` owns.
            let _ = unsafe { GetExitCodeProcess(h.process.0, &mut code) };
            log(&format!("the screen host ended ({code})"));
            put_monitors_back(h.session);
            if h.started.elapsed() < Duration::from_secs(30) {
                next_start = Instant::now() + wait;
                wait = (wait * 2).min(Duration::from_secs(30));
            } else {
                wait = Duration::from_secs(1);
            }
        } else {
            // A handle went bad: don't spin.
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    if let Some(h) = host {
        end_host(h);
    }
}

fn end_host(host: Host) {
    let session = host.session;
    host.end();
    put_monitors_back(session);
}

/// Turns the virtual display off if the screen host, now gone, left it on:
/// it is the main monitor meanwhile, and nobody here can see it. A program in `session`
/// does it, as the service's own has no monitors to arrange.
fn put_monitors_back(session: u32) {
    use super::virtual_display::{State, state, take_away};
    let on = || matches!(state(), Ok(State::On));
    if !on() {
        return;
    }
    let done = start_in(session, "virtual-display off").map(|process| {
        // SAFETY: a process handle this owns.
        unsafe { WaitForSingleObject(process.0, 8_000) == WAIT_OBJECT_0 }
    });
    if matches!(done, Ok(true)) && !on() {
        log("turned off the virtual display the screen host left on");
        return;
    }
    // Without its device Windows goes back to the monitors by itself.
    match take_away() {
        Ok(()) => log("took away the virtual display the screen host left on"),
        Err(e) => log(&format!("the virtual display is still on: {e}")),
    }
}

/// Starts `otherdesk screen-host` in `session`.
fn start_host(home: &Path, session: u32) -> Result<Host> {
    let process = start_in(session, &format!("screen-host --home \"{}\"", home.display()))?;
    Ok(Host { process, session, started: Instant::now() })
}

/// Starts this program with `args` as SYSTEM in `session`, its output going
/// to `screen-host.log`.
fn start_in(session: u32, args: &str) -> Result<Owned> {
    let exe = std::env::current_exe().map_err(|e| PlatformError::Os(format!("finding this program: {e}")))?;
    // Without a safe place for its log, the screen host still runs.
    let log_path = match protected_log_dir() {
        Ok(dir) => {
            trim_log(&dir.join("screen-host.log"));
            trim_log(&dir.join("service.log"));
            dir.join("screen-host.log")
        }
        Err(_) => PathBuf::from("NUL"),
    };
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| PlatformError::Os(format!("opening {}: {e}", log_path.display())))?;
    let out_handle = HANDLE(out.as_raw_handle());
    let mut line = wide(&format!("\"{}\" {args}", exe.display()));
    let mut desktop = wide("winsta0\\default");
    // SAFETY: tokens and handles owned here; strings that outlive the
    // calls.
    unsafe {
        let mut own = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own).map_err(|e| os("reading its token", e))?;
        let own = Owned(own);
        let mut token = HANDLE::default();
        DuplicateTokenEx(own.0, TOKEN_ALL_ACCESS, None, SecurityIdentification, TokenPrimary, &mut token)
            .map_err(|e| os("copying its token", e))?;
        let token = Owned(token);
        SetTokenInformation(token.0, TokenSessionId, (&raw const session).cast(), 4)
            .map_err(|e| os("moving to the console's session", e))?;
        SetHandleInformation(out_handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
            .map_err(|e| os("sharing the log", e))?;
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            dwFlags: STARTF_USESTDHANDLES,
            hStdOutput: out_handle,
            hStdError: out_handle,
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        CreateProcessAsUserW(
            Some(token.0),
            PCWSTR::null(),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            None,
            PCWSTR::null(),
            &startup,
            &mut process,
        )
        .map_err(|e| os(&format!("starting {args}"), e))?;
        drop(Owned(process.hThread));
        Ok(Owned(process.hProcess))
    }
}

/// Presses Ctrl+Alt+Del on the console, as only a service may.
fn press_ctrl_alt_del() {
    // SAFETY: Windows' own library and the function it exports, with the
    // signature it documents.
    unsafe {
        let Ok(sas) = LoadLibraryW(w!("sas.dll")) else {
            log("Ctrl+Alt+Del: no sas.dll");
            return;
        };
        let Some(send) = GetProcAddress(sas, s!("SendSAS")) else {
            log("Ctrl+Alt+Del: no SendSAS");
            return;
        };
        let send: unsafe extern "system" fn(i32) = std::mem::transmute(send);
        // FALSE: as a service, not as the person.
        send(0);
        log("pressed Ctrl+Alt+Del");
    }
}

/// A folder for one test, removed when dropped.
#[cfg(test)]
struct Scratch(PathBuf);

#[cfg(test)]
impl Scratch {
    fn new() -> Self {
        use std::sync::atomic::AtomicU32;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("otherdesk-service-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst));
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
