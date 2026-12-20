//! Per-stream, interruptible frame deadlines. No system timer resolution change.
#![allow(unsafe_code)]

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;
use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE, SetEvent, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForMultipleObjects, WaitForSingleObject,
};

/// One waiter (the sender), notified by any thread. An auto-reset event
/// remembers a notification that arrived just before the sender waited.
pub struct FrameTimer {
    event: OwnedHandle,
    timer: OwnedHandle,
}

impl FrameTimer {
    pub fn new() -> Option<Self> {
        // SAFETY: both handles are unnamed, newly created and immediately
        // owned, including on failure to create the second one.
        unsafe {
            let timer = CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0);
            let timer = OwnedHandle::from_raw_handle(timer.ok()?.0);
            let event = OwnedHandle::from_raw_handle(CreateEventW(None, false, false, None).ok()?.0);
            Some(Self { event, timer })
        }
    }

    pub fn notify(&self) {
        // SAFETY: the event stays open for the duration of this borrow.
        let _ = unsafe { SetEvent(HANDLE(self.event.as_raw_handle())) };
    }

    /// True for a notification, false for a timeout.
    pub fn wait(&self, timeout: Duration) -> bool {
        let event = HANDLE(self.event.as_raw_handle());
        let timer = HANDLE(self.timer.as_raw_handle());
        // Negative values are relative, in 100 ns units. Re-arming clears
        // any earlier timer signal, never the separate notification event.
        let due = -i64::try_from(timeout.as_nanos().div_ceil(100)).unwrap_or(i64::MAX);
        // SAFETY: both handles remain live, the one-shot timer takes no
        // callback, and the handle array and due time outlive the calls.
        unsafe {
            if due != 0 && SetWaitableTimer(timer, &due, 0, None, None, false).is_ok() {
                let result = WaitForMultipleObjects(&[event, timer], false, INFINITE);
                if result != WAIT_FAILED {
                    return result == WAIT_OBJECT_0;
                }
            }
            // A failed arm must still block and remain interruptible.
            let ms = timeout.as_nanos().div_ceil(1_000_000).min(u128::from(INFINITE - 1));
            WaitForSingleObject(event, ms as u32) == WAIT_OBJECT_0
        }
    }
}
