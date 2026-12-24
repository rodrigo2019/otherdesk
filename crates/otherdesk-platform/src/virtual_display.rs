//! A virtual display (Windows): a monitor that exists only in Windows, for
//! showing a computer at the size and refresh rate of the screen it is
//! watched on. Needs a driver of its own, which setup offers. Elsewhere,
//! there is none.

#[cfg(windows)]
pub use crate::screen::OwnMonitors;
#[cfg(windows)]
pub use crate::win32::virtual_display::{
    Mode, Shown, State, VirtualDisplay, guard, install, put_monitors_back, shown, state, turn_off, uninstall,
};

#[cfg(not(windows))]
mod elsewhere {
    use std::path::Path;

    use crate::{PlatformError, Result};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum State {
        NotInstalled,
        SomeoneElses,
        Off,
        On,
    }

    pub fn state() -> Result<State> {
        Ok(State::NotInstalled)
    }

    pub fn install(_inf: &Path) -> Result<()> {
        Err(PlatformError::Unsupported)
    }

    pub fn uninstall() -> Result<()> {
        Err(PlatformError::Unsupported)
    }

    pub fn put_monitors_back() -> Result<bool> {
        Ok(false)
    }
}
#[cfg(not(windows))]
pub use elsewhere::{State, install, put_monitors_back, state, uninstall};
