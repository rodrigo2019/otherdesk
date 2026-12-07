//! Making, naming and removing virtual desktops. Windows has no public API
//! for that, only Explorer's own internal interface, reached through the
//! "immersive shell" service. Its IID and method order change between
//! Windows releases, but always together: each layout below goes with one
//! IID, and with any other Windows answers no to every IID we know, so we
//! never call a method in the wrong place.
//!
//! The 24H2 layout was read from the marshaling proxy for these interfaces
//! in `actxprxy.dll` (the method count and every parameter's type); it is
//! the same on build 28000.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::null_mut;

use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IServiceProvider,
};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface};

use crate::desktops::DesktopId;
use crate::{PlatformError, Result};

const CLSID_IMMERSIVE_SHELL: GUID = GUID::from_u128(0xC2F03A33_21F5_47FA_B4BB_156362A2F239);
const SERVICE_DESKTOPS: GUID = GUID::from_u128(0xC5E0CDCA_7B6E_41B2_9FC4_D93975CC467B);

/// Where the methods we call sit in `IVirtualDesktopManagerInternal`'s
/// table, counting IUnknown's three.
struct Layout {
    iid: GUID,
    /// `GetAdjacentDesktop(desktop, direction, out desktop)`
    adjacent: usize,
    /// `CreateDesktop(out desktop)`
    create: usize,
    /// `RemoveDesktop(desktop, fallback)`
    remove: usize,
    /// `FindDesktop(&GUID, out desktop)`
    find: usize,
    /// `SetDesktopName(desktop, HSTRING)`
    set_name: usize,
}

const LAYOUTS: [Layout; 2] = [
    // Windows 11 24H2 and later (builds 26100, 28000).
    Layout {
        iid: GUID::from_u128(0x53F5CA0B_158F_4124_900C_057158060B27),
        adjacent: 8,
        create: 11,
        remove: 13,
        find: 14,
        set_name: 16,
    },
    // Windows 11 23H2 (build 22631): no SwitchDesktopAndMoveForegroundView
    // at 10, so everything after it is one place earlier.
    Layout {
        iid: GUID::from_u128(0xA3175F2D_239C_4BD2_8AA0_EEBA8B0B138E),
        adjacent: 8,
        create: 10,
        remove: 12,
        find: 13,
        set_name: 15,
    },
];

/// `IVirtualDesktop::GetId(out GUID)`, the same on both.
const GET_ID: usize = 4;
const LEFT: i32 = 3;
const RIGHT: i32 = 4;

type OutObject = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type GetId = unsafe extern "system" fn(*mut c_void, *mut GUID) -> HRESULT;
type Find = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
type Adjacent = unsafe extern "system" fn(*mut c_void, *mut c_void, i32, *mut *mut c_void) -> HRESULT;
type Remove = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT;
type SetName = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT;

/// Makes a desktop at the end of the list, named `name`.
pub(crate) fn create(name: &str) -> Result<DesktopId> {
    let name = name.to_owned();
    on_com_thread(move |m| {
        let desktop = m.create()?;
        m.set_name(&desktop, &name)?;
        m.id(&desktop)
    })
}

pub(crate) fn rename(id: &DesktopId, name: &str) -> Result<()> {
    let (id, name) = (id.clone(), name.to_owned());
    on_com_thread(move |m| {
        let desktop = m.find(&id)?;
        m.set_name(&desktop, &name)
    })
}

/// Removes a desktop; its windows move to the one next to it.
pub(crate) fn remove(id: &DesktopId) -> Result<()> {
    let id = id.clone();
    on_com_thread(move |m| {
        let desktop = m.find(&id)?;
        let fallback = m.adjacent(&desktop, LEFT).or_else(|_| m.adjacent(&desktop, RIGHT))?;
        m.remove(&desktop, &fallback)
    })
}

/// Whether this Windows lets us make desktops.
pub(crate) fn supported() -> bool {
    on_com_thread(|_| Ok(())).is_ok()
}

/// Runs `f` with the manager on a thread of its own in the multithreaded
/// apartment, whatever apartment the caller's thread is in.
fn on_com_thread<T: Send + 'static>(f: impl FnOnce(&Manager) -> Result<T> + Send + 'static) -> Result<T> {
    std::thread::spawn(move || {
        // SAFETY: initializes COM on this new thread, undone below.
        let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if init.is_err() {
            return Err(os("starting COM", init.into()));
        }
        let result = Manager::new().and_then(|m| f(&m));
        // SAFETY: the matching uninitialize; every COM object is gone.
        unsafe { CoUninitialize() };
        result
    })
    .join()
    .unwrap_or_else(|_| Err(PlatformError::Os("the virtual desktop thread panicked".into())))
}

struct Manager {
    this: IUnknown,
    layout: &'static Layout,
}

impl Manager {
    fn new() -> Result<Self> {
        // SAFETY: plain COM calls; QueryService writes an interface pointer
        // of the IID asked for, which `from_raw` takes ownership of.
        unsafe {
            let shell: IServiceProvider = CoCreateInstance(&CLSID_IMMERSIVE_SHELL, None, CLSCTX_LOCAL_SERVER)
                .map_err(|e| os("reaching Explorer", e))?;
            for layout in &LAYOUTS {
                let mut raw = null_mut();
                let hr =
                    (Interface::vtable(&shell).QueryService)(shell.as_raw(), &SERVICE_DESKTOPS, &layout.iid, &mut raw);
                if hr.is_ok() && !raw.is_null() {
                    return Ok(Manager { this: IUnknown::from_raw(raw), layout });
                }
            }
        }
        Err(PlatformError::Os("this version of Windows doesn't let other programs make desktops".into()))
    }

    fn create(&self) -> Result<IUnknown> {
        let mut raw = null_mut();
        // SAFETY: `create` holds `CreateDesktop(out IVirtualDesktop)`.
        let hr = unsafe { self.method::<OutObject>(self.layout.create)(self.this.as_raw(), &mut raw) };
        owned(hr, raw, "making a desktop")
    }

    fn set_name(&self, desktop: &IUnknown, name: &str) -> Result<()> {
        let name = HSTRING::from(name);
        // SAFETY: `set_name` holds `SetDesktopName(IVirtualDesktop, HSTRING)`,
        // which takes the string by value; we keep ownership of it.
        let hr = unsafe {
            self.method::<SetName>(self.layout.set_name)(
                self.this.as_raw(),
                desktop.as_raw(),
                std::mem::transmute_copy(&name),
            )
        };
        hr.ok().map_err(|e| os("naming the desktop", e))
    }

    fn id(&self, desktop: &IUnknown) -> Result<DesktopId> {
        let mut guid = GUID::zeroed();
        // SAFETY: slot 4 of IVirtualDesktop is `GetId(out GUID)`.
        let hr = unsafe { slot::<GetId>(desktop, GET_ID)(desktop.as_raw(), &mut guid) };
        hr.ok().map_err(|e| os("reading the desktop's ID", e))?;
        Ok(DesktopId(format!("{{{guid:?}}}")))
    }

    fn find(&self, id: &DesktopId) -> Result<IUnknown> {
        let guid = parse(id).ok_or_else(|| PlatformError::Os(format!("{} isn't a desktop ID", id.0)))?;
        let mut raw = null_mut();
        // SAFETY: `find` holds `FindDesktop(const GUID*, out IVirtualDesktop)`.
        let hr = unsafe { self.method::<Find>(self.layout.find)(self.this.as_raw(), &guid, &mut raw) };
        owned(hr, raw, "finding the desktop")
    }

    fn adjacent(&self, desktop: &IUnknown, direction: i32) -> Result<IUnknown> {
        let mut raw = null_mut();
        // SAFETY: `adjacent` holds `GetAdjacentDesktop(IVirtualDesktop, int, out IVirtualDesktop)`.
        let hr = unsafe {
            self.method::<Adjacent>(self.layout.adjacent)(self.this.as_raw(), desktop.as_raw(), direction, &mut raw)
        };
        owned(hr, raw, "finding a desktop next to it")
    }

    fn remove(&self, desktop: &IUnknown, fallback: &IUnknown) -> Result<()> {
        // SAFETY: `remove` holds `RemoveDesktop(IVirtualDesktop, IVirtualDesktop fallback)`.
        let hr = unsafe {
            self.method::<Remove>(self.layout.remove)(self.this.as_raw(), desktop.as_raw(), fallback.as_raw())
        };
        hr.ok().map_err(|e| os("removing the desktop", e))
    }

    /// The manager's method at `index`, as a function of type `F`.
    ///
    /// # Safety
    /// `F` must be that method's real signature.
    unsafe fn method<F: Copy>(&self, index: usize) -> F {
        // SAFETY: passed on to the caller.
        unsafe { slot(&self.this, index) }
    }
}

/// Entry `index` of `object`'s method table, as a function of type `F`.
///
/// # Safety
/// The table must have that many entries and `F` must be the method's
/// signature.
unsafe fn slot<F: Copy>(object: &IUnknown, index: usize) -> F {
    // SAFETY: a COM object starts with a pointer to its method table.
    unsafe {
        let table = *(object.as_raw() as *const *const *const c_void);
        std::mem::transmute_copy(&*table.add(index))
    }
}

/// Takes ownership of an interface pointer a method wrote.
fn owned(hr: HRESULT, raw: *mut c_void, doing: &str) -> Result<IUnknown> {
    hr.ok().map_err(|e| os(doing, e))?;
    if raw.is_null() {
        return Err(PlatformError::Os(format!("{doing}: nothing came back")));
    }
    // SAFETY: a non-null interface pointer the method handed us one reference to.
    Ok(unsafe { IUnknown::from_raw(raw) })
}

fn os(doing: &str, e: windows::core::Error) -> PlatformError {
    PlatformError::Os(format!("{doing}: {}", e.message()))
}

/// The GUID in a desktop ID like `{DDB668D1-31EB-448B-A36A-D641DE4AF8D1}`.
fn parse(id: &DesktopId) -> Option<GUID> {
    let hex: String = id.0.chars().filter(char::is_ascii_hexdigit).collect();
    if hex.len() != 32 || id.0.chars().filter(|c| *c == '-').count() != 4 {
        return None;
    }
    u128::from_str_radix(&hex, 16).ok().map(GUID::from_u128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_ids_turn_back_into_guids() {
        let id = DesktopId("{DDB668D1-31EB-448B-A36A-D641DE4AF8D1}".into());
        let guid = parse(&id).unwrap();
        assert_eq!(guid, GUID::from_u128(0xDDB668D1_31EB_448B_A36A_D641DE4AF8D1));
        assert_eq!(format!("{{{guid:?}}}"), id.0);
        assert!(parse(&DesktopId("{default}".into())).is_none());
    }

    /// Makes a real desktop on this computer, renames it and removes it.
    /// Ignored by default since it changes the desktops of whoever runs it:
    /// `cargo test -p otherdesk-platform -- --ignored desktops_can_be_made`.
    #[test]
    #[ignore]
    fn desktops_can_be_made_named_and_removed() {
        use crate::desktops::Desktops;
        let mut desktops = crate::win32::desktops::WindowsDesktops::new().unwrap();
        let before = desktops.list().unwrap();
        let id = create("Otherdesk test").unwrap();
        let after = desktops.list().unwrap();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(after.last().map(|d| (&d.id, d.name.as_str())), Some((&id, "Otherdesk test")));
        rename(&id, "Otherdesk test, renamed").unwrap();
        assert!(desktops.list().unwrap().iter().any(|d| d.id == id && d.name == "Otherdesk test, renamed"));
        remove(&id).unwrap();
        assert_eq!(desktops.list().unwrap(), before);
    }
}
