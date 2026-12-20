//! Wake the encoding thread on actual MFT events, not a 1 ms polling loop.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Duration;

use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult, IMFMediaEventGenerator,
};
use windows::core::{Ref, Result, implement};

struct Completion(IMFAsyncResult);

// SAFETY: the MF async result is free-threaded; only the receiving thread
// calls EndGetEvent, exactly once for each completed request it consumes.
unsafe impl Send for Completion {}

#[implement(IMFAsyncCallback)]
struct Notify(SyncSender<Completion>);

impl IMFAsyncCallback_Impl for Notify_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into()) // Use MF's standard work queue.
    }

    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> Result<()> {
        // The receiver can be gone if the driver completed during shutdown.
        let _ = self.0.try_send(Completion(result.ok()?.clone()));
        Ok(())
    }
}

pub(super) struct Events {
    source: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    receiver: Receiver<Completion>,
}

impl Events {
    pub fn new(source: IMFMediaEventGenerator) -> Result<Self> {
        let (tx, receiver) = sync_channel(1);
        let callback: IMFAsyncCallback = Notify(tx).into();
        // SAFETY: only one request is outstanding. The callback owns no
        // reference to the MFT and can't keep a failed encoder alive.
        unsafe { source.BeginGetEvent(&callback, None)? };
        Ok(Self { source, callback, receiver })
    }

    pub fn next(&self, wait: Duration) -> Result<Option<u32>> {
        let Ok(Completion(result)) = self.receiver.recv_timeout(wait) else { return Ok(None) };
        // SAFETY: this result belongs to the sole request on this generator.
        unsafe {
            let event = self.source.EndGetEvent(&result)?;
            event.GetStatus()?.ok()?;
            let kind = event.GetType()?;
            self.source.BeginGetEvent(&self.callback, None)?;
            Ok(Some(kind))
        }
    }
}
