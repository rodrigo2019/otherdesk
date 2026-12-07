//! OS integration for Otherdesk.
//!
//! These traits are what the rest of Otherdesk needs from the operating
//! system. Each OS gets a backend module that implements them; none exist yet
//! (Windows comes first, see the roadmap in the README).

use otherdesk_proto::InputEvent;

pub type Result<T> = std::result::Result<T, PlatformError>;

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("not supported on this platform yet")]
    Unsupported,
    #[error("{0}")]
    Os(String),
}

/// Identifies one virtual desktop, as the OS names it (a GUID on Windows).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DesktopId(pub String);

/// The OS's virtual desktops. Otherdesk binds some of them to remote
/// computers: switching to a bound desktop hands input to that computer.
pub trait VirtualDesktops {
    fn list(&self) -> Result<Vec<DesktopId>>;
    fn current(&self) -> Result<DesktopId>;
    /// Blocks until the user switches desktop, then returns the new one.
    fn wait_for_switch(&self) -> Result<DesktopId>;
}

pub trait Clipboard {
    fn read_text(&mut self) -> Result<Option<String>>;
    fn write_text(&mut self, text: &str) -> Result<()>;
}

/// Takes mouse and keyboard away from the local machine while a remote
/// desktop is active, and hands each event to Otherdesk instead.
pub trait InputCapture {
    fn start(&mut self) -> Result<()>;
    fn next_event(&mut self) -> Result<InputEvent>;
    fn stop(&mut self) -> Result<()>;
}

/// Replays events that arrived from another computer.
pub trait InputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()>;
}
