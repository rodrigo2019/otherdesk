//! The OS's virtual desktops: which there are, which one is showing, and
//! noticing when that changes.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::{PlatformError, Result};

/// Identifies one virtual desktop, as the OS names it (a GUID like
/// `{DDB668D1-31EB-448B-A36A-D641DE4AF8D1}` on Windows).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct DesktopId(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desktop {
    pub id: DesktopId,
    /// The name the person gave it, or "Desktop 2" and so on.
    pub name: String,
}

pub trait Desktops: Send {
    /// Every virtual desktop, in the order the OS shows them.
    fn list(&mut self) -> Result<Vec<Desktop>>;
    /// The one showing now.
    fn current(&mut self) -> Result<DesktopId>;
    /// Returns when the desktops may have changed (another one is showing,
    /// one was added or renamed), or after `timeout` anyway.
    fn wait_change(&mut self, timeout: Duration) -> Result<()>;
    /// Something to make and remove desktops with, where the OS lets
    /// other programs do that.
    fn editor(&self) -> Option<Arc<dyn DesktopEditor>> {
        None
    }
}

/// Makes, names and removes virtual desktops.
pub trait DesktopEditor: Send + Sync {
    /// Makes a desktop at the end of the list, named `name`, without
    /// switching to it.
    fn create(&self, name: &str) -> Result<DesktopId>;
    fn rename(&self, id: &DesktopId, name: &str) -> Result<()>;
    /// Removes a desktop; its windows move to a desktop next to it.
    fn remove(&self, id: &DesktopId) -> Result<()>;
}

/// This computer's virtual desktops, or `Unsupported` where there is no
/// backend yet.
pub fn system_desktops() -> Result<Box<dyn Desktops>> {
    #[cfg(windows)]
    {
        Ok(Box::new(crate::win32::desktops::WindowsDesktops::new()?))
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported)
    }
}

/// Virtual desktops in memory, for tests. Clones share them, so a test can
/// switch desktops while the code under test watches another clone.
#[derive(Clone)]
pub struct MemoryDesktops(Arc<(Mutex<MemoryState>, Condvar)>);

struct MemoryState {
    list: Vec<Desktop>,
    current: usize,
    changes: u64,
    made: usize,
}

impl MemoryDesktops {
    /// Desktops with these names, the first one showing.
    pub fn new(names: &[&str]) -> Self {
        let list = names
            .iter()
            .enumerate()
            .map(|(i, n)| Desktop { id: DesktopId(format!("desktop-{i}")), name: (*n).to_owned() })
            .collect();
        MemoryDesktops(Arc::new((Mutex::new(MemoryState { list, current: 0, changes: 0, made: 0 }), Condvar::new())))
    }

    pub fn id(&self, index: usize) -> DesktopId {
        self.lock().list[index].id.clone()
    }

    /// Shows desktop `index`, as the person switching would.
    pub fn switch_to(&self, index: usize) {
        let mut st = self.lock();
        st.current = index;
        st.changes += 1;
        self.0.1.notify_all();
    }

    /// Every desktop's name, in order.
    pub fn names(&self) -> Vec<String> {
        self.lock().list.iter().map(|d| d.name.clone()).collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryState> {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn change(&self, f: impl FnOnce(&mut MemoryState) -> Result<()>) -> Result<()> {
        let mut st = self.lock();
        f(&mut st)?;
        st.changes += 1;
        self.0.1.notify_all();
        Ok(())
    }
}

impl DesktopEditor for MemoryDesktops {
    fn create(&self, name: &str) -> Result<DesktopId> {
        let mut id = None;
        self.change(|st| {
            st.made += 1;
            let new = DesktopId(format!("made-{}", st.made));
            st.list.push(Desktop { id: new.clone(), name: name.to_owned() });
            id = Some(new);
            Ok(())
        })?;
        Ok(id.expect("set above"))
    }

    fn rename(&self, id: &DesktopId, name: &str) -> Result<()> {
        self.change(|st| match st.list.iter_mut().find(|d| d.id == *id) {
            Some(d) => {
                d.name = name.to_owned();
                Ok(())
            }
            None => Err(PlatformError::Os("no such desktop".into())),
        })
    }

    fn remove(&self, id: &DesktopId) -> Result<()> {
        self.change(|st| {
            let i = st.list.iter().position(|d| d.id == *id).ok_or(PlatformError::Os("no such desktop".into()))?;
            if st.list.len() == 1 {
                return Err(PlatformError::Os("that's the last desktop".into()));
            }
            st.list.remove(i);
            if st.current >= i && st.current > 0 {
                st.current -= 1;
            }
            Ok(())
        })
    }
}

impl Desktops for MemoryDesktops {
    fn list(&mut self) -> Result<Vec<Desktop>> {
        Ok(self.lock().list.clone())
    }

    fn current(&mut self) -> Result<DesktopId> {
        let st = self.lock();
        st.list.get(st.current).map(|d| d.id.clone()).ok_or_else(|| PlatformError::Os("no desktops".into()))
    }

    fn wait_change(&mut self, timeout: Duration) -> Result<()> {
        let st = self.lock();
        let seen = st.changes;
        let _ = self.0.1.wait_timeout_while(st, timeout, |st| st.changes == seen);
        Ok(())
    }

    fn editor(&self) -> Option<Arc<dyn DesktopEditor>> {
        Some(Arc::new(self.clone()))
    }
}
