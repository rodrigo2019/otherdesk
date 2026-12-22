//! Keeping this computer awake while someone watches its screen: Windows
//! counts only this computer's own mouse and keyboard, or input made here,
//! as someone being there, and a watcher who just looks makes none.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};
use windows::core::{BOOL, PWSTR, link, w};

use crate::win32::session::Owned;

/// `POWER_REQUEST_TYPE`: the monitors stay on.
const DISPLAY_REQUIRED: i32 = 0;
/// `POWER_REQUEST_TYPE`: the computer doesn't go to sleep by itself.
const SYSTEM_REQUIRED: i32 = 1;

link!("kernel32.dll" "system" fn PowerCreateRequest(context: *const REASON_CONTEXT) -> HANDLE);
link!("kernel32.dll" "system" fn PowerSetRequest(request: HANDLE, kind: i32) -> BOOL);

/// Keeps the computer and its monitors on for as long as this lives.
/// `powercfg /requests` lists it. The person can still put the computer to
/// sleep or lock it.
pub(super) struct KeepAwake {
    /// Closing it takes back what was asked with it.
    _request: Owned,
}

impl KeepAwake {
    pub fn new() -> Option<Self> {
        let reason = w!("Someone is watching this computer's screen with Otherdesk");
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(reason.0.cast_mut()) },
        };
        // SAFETY: Windows copies the constant reason and doesn't write to
        // it; the handle is ours, closed when dropped.
        unsafe {
            let request = PowerCreateRequest(&context);
            if request.is_invalid() {
                return None;
            }
            let request = Owned(request);
            let display = PowerSetRequest(request.0, DISPLAY_REQUIRED).as_bool();
            let system = PowerSetRequest(request.0, SYSTEM_REQUIRED).as_bool();
            (display || system).then_some(KeepAwake { _request: request })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    link!("powrprof.dll" "system" fn CallNtPowerInformation(
        level: i32, input: *const u8, input_len: u32, output: *mut u32, output_len: u32) -> i32);

    #[test]
    fn windows_keeps_the_computer_and_its_monitors_on() {
        let awake = KeepAwake::new().expect("Windows refused to stay awake");
        // SystemExecutionState: one ULONG, what all programs ask for.
        let mut state = 0u32;
        // SAFETY: room for the ULONG it writes.
        assert_eq!(unsafe { CallNtPowerInformation(16, std::ptr::null(), 0, &mut state, 4) }, 0);
        // ES_SYSTEM_REQUIRED and ES_DISPLAY_REQUIRED.
        assert_eq!(state & 3, 3, "{state:#x}");
        drop(awake);
    }
}
