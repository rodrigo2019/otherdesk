//! A virtual display: a monitor that exists only in Windows, so a computer
//! can be shown at the exact size and refresh rate of the screen it is
//! watched on, whatever its own monitor does.
//!
//! The driver is [Virtual Display Driver][vdd] (MIT). It has no command for
//! plugging its monitor in and out: the monitor is there for as long as the
//! driver's device is enabled, and the driver reads its display modes from
//! a file each time that happens. So turning the display on is writing the
//! mode, enabling the device and arranging that monitor with the computer's
//! own, as [`OwnMonitors`] says; turning it off is the same backwards. The
//! driver's own pipe, which any program may write to, isn't used.
//!
//! The arrangement with the virtual display is never saved: once its
//! device is disabled, Windows goes back to the monitors in Settings, also
//! when it was another program that disabled it because this one crashed
//! ([`guard`]).
//!
//! [vdd]: https://github.com/VirtualDrivers/Virtual-Display-Driver

#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DISABLE_PERSIST, CM_DISABLE_UI_NOT_OK, CM_Disable_DevNode, CM_Enable_DevNode, CM_Get_DevNode_Status,
    CM_MapCrToWin32Err, CM_PROB, CM_PROB_DISABLED, CONFIGRET, CR_SUCCESS, DICD_GENERATE_ID, DIF_REGISTERDEVICE,
    DIF_REMOVE, DN_STARTED, GUID_DEVCLASS_DISPLAY, HDEVINFO, SETUP_DI_GET_CLASS_DEVS_FLAGS, SP_DEVINFO_DATA,
    SPDRP_DRIVER, SPDRP_HARDWAREID, SUOI_FORCEDELETE, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
    SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW, SetupDiSetDeviceRegistryPropertyW,
    SetupUninstallOEMInfW, UPDATEDRIVERFORPLUGANDPLAYDEVICES_FLAGS, UpdateDriverForPlugAndPlayDevicesW,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_0, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_RATIONAL, DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
    DISPLAYCONFIG_SOURCE_MODE, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ALL_PATHS,
    QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY,
    SDC_TOPOLOGY_EXTEND, SDC_USE_DATABASE_CURRENT, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SET_DISPLAY_CONFIG_FLAGS,
    SetDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID, POINTL, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_SZ, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::core::{HRESULT, PCWSTR, w};

use super::service::protected_log_dir;
use super::session::{Owned, is_elevated, is_system};
use crate::screen::{HeldDisplay, OwnMonitors};
use crate::{PlatformError, Result};

const HARDWARE_ID: &str = r"Root\MttVDD";
/// Where the driver looks up which folder its settings are in.
const DRIVER_KEY: PCWSTR = w!(r"SOFTWARE\MikeTheTech\VirtualDisplayDriver");
const DRIVER_FOLDER: PCWSTR = w!("VDDPATH");
/// The name the driver gives its settings.
const SETTINGS: &str = "vdd_settings.xml";
/// How long Windows may take to notice a monitor that comes or goes.
const NOTICED: Duration = Duration::from_secs(10);
const LOOK_AGAIN: Duration = Duration::from_millis(50);
/// `DISPLAYCONFIG_PATH_ACTIVE` and `DISPLAYCONFIG_PATH_MODE_IDX_INVALID`,
/// which the bindings leave out.
const PATH_ACTIVE: u32 = 1;
const NO_MODE: u32 = u32::MAX;

fn failed(what: &str, e: &windows::core::Error) -> PlatformError {
    PlatformError::Os(format!("{what}: {}", e.message()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// A size and refresh rate for the virtual display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}@{}", self.width, self.height, self.hz)
    }
}

impl std::str::FromStr for Mode {
    type Err = PlatformError;

    /// `2880x1800@120`; without a rate, 60 Hz.
    fn from_str(s: &str) -> Result<Self> {
        let parse = || {
            let (size, hz) = s.split_once('@').unwrap_or((s, "60"));
            let (width, height) = size.split_once('x')?;
            Some(Mode { width: width.parse().ok()?, height: height.parse().ok()?, hz: hz.parse().ok()? })
        };
        parse()
            .filter(Mode::allowed)
            .ok_or_else(|| PlatformError::Os(format!("{s:?} isn't a display mode such as 2880x1800@120")))
    }
}

impl Mode {
    /// The size comes from another computer: only what a monitor may be.
    /// Video needs even sides.
    fn allowed(&self) -> bool {
        (640..=7680).contains(&self.width)
            && (480..=4320).contains(&self.height)
            && self.width.is_multiple_of(2)
            && self.height.is_multiple_of(2)
            && (24..=240).contains(&self.hz)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    NotInstalled,
    /// The driver is there for another program, which set it up.
    SomeoneElses,
    Off,
    On,
}

/// A monitor Windows shows its desktop on now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub mode: Mode,
    pub is_virtual: bool,
    /// Its top left corner.
    pub at: (i32, i32),
}

impl Shown {
    /// The one with the taskbar, where new windows open.
    pub fn is_main(&self) -> bool {
        self.at == (0, 0)
    }
}

/// Whether the virtual display is on in `mode`, with the computer's own
/// monitors as `own` says.
fn shows(now: &[Shown], mode: Mode, own: OwnMonitors) -> bool {
    let alone = now.len() == 1;
    now.iter().any(|s| {
        s.is_virtual
            && s.mode == mode
            && match own {
                // With no other monitor it is the main one anyway.
                OwnMonitors::Unchanged => s.is_main() == alone,
                OwnMonitors::Secondary => s.is_main(),
                OwnMonitors::Off => alone,
            }
    })
}

/// Which monitor the virtual display is, counted from left to right then
/// top to bottom, as captures count them.
fn number(now: &[Shown]) -> Option<usize> {
    let ours = now.iter().find(|s| s.is_virtual)?;
    Some(now.iter().filter(|s| s.at < ours.at).count())
}

/// What the driver reads each time its device is enabled.
fn settings(mode: Mode) -> String {
    let Mode { width, height, hz } = mode;
    format!(
        "<?xml version='1.0' encoding='utf-8'?>
<vdd_settings>
    <monitors><count>1</count></monitors>
    <gpu><friendlyname>default</friendlyname></gpu>
    <resolutions>
        <resolution><width>{width}</width><height>{height}</height><refresh_rate>{hz}</refresh_rate></resolution>
    </resolutions>
    <logging>
        <SendLogsThroughPipe>false</SendLogsThroughPipe>
        <logging>false</logging>
        <debuglogging>false</debuglogging>
    </logging>
    <colour><SDR10bit>false</SDR10bit><HDRPlus>false</HDRPlus><ColourFormat>RGB</ColourFormat></colour>
    <cursor>
        <HardwareCursor>true</HardwareCursor>
        <CursorMaxX>128</CursorMaxX>
        <CursorMaxY>128</CursorMaxY>
        <AlphaCursorSupport>true</AlphaCursorSupport>
    </cursor>
    <iddcx><D3D12SwapChain>true</D3D12SwapChain></iddcx>
</vdd_settings>
"
    )
}

/// The folder the driver's settings are in: only administrators may change
/// it, since the driver believes whatever it reads.
fn folder() -> Result<PathBuf> {
    let dir = protected_log_dir()?.join("virtual-display");
    std::fs::create_dir_all(&dir).map_err(|e| PlatformError::Os(format!("making {}: {e}", dir.display())))?;
    Ok(dir)
}

fn write_settings(mode: Mode) -> Result<()> {
    let path = folder()?.join(SETTINGS);
    std::fs::write(&path, settings(mode)).map_err(|e| PlatformError::Os(format!("writing {}: {e}", path.display())))
}

/// The text up to the first NUL.
fn text_of(c: impl IntoIterator<Item = u16>) -> String {
    String::from_utf16_lossy(&c.into_iter().take_while(|c| *c != 0).collect::<Vec<_>>())
}

/// The folder the driver was told its settings are in.
fn told_folder() -> Option<PathBuf> {
    registry_text(DRIVER_KEY, DRIVER_FOLDER).map(PathBuf::from)
}

/// A text value of a key under `HKEY_LOCAL_MACHINE`.
fn registry_text(key: PCWSTR, value: PCWSTR) -> Option<String> {
    let mut text = [0u16; 260];
    let mut size = size_of_val(&text) as u32;
    // SAFETY: `size` says how many bytes `text` holds.
    let found = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            value,
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    (found == ERROR_SUCCESS).then(|| text_of(text))
}

/// A list of devices, let go of when dropped.
struct Devices(HDEVINFO);

impl Drop for Devices {
    fn drop(&mut self) {
        // SAFETY: made by the calls that return this type, closed once.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

/// The driver's device.
struct Device {
    list: Devices,
    data: SP_DEVINFO_DATA,
    /// Such as `ROOT\DISPLAY\0000`.
    id: String,
}

fn blank() -> SP_DEVINFO_DATA {
    SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() }
}

impl Device {
    fn find() -> Result<Option<Device>> {
        // SAFETY: each buffer goes with its size, each structure carries
        // its own.
        unsafe {
            let list = SetupDiGetClassDevsW(
                Some(&GUID_DEVCLASS_DISPLAY),
                PCWSTR::null(),
                None,
                SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
            )
            .map_err(|e| failed("listing display devices", &e))?;
            let list = Devices(list);
            for i in 0.. {
                let mut data = blank();
                if SetupDiEnumDeviceInfo(list.0, i, &mut data).is_err() {
                    break;
                }
                let mut ids = [0u8; 1024];
                if SetupDiGetDeviceRegistryPropertyW(list.0, &data, SPDRP_HARDWAREID, None, Some(&mut ids), None)
                    .is_err()
                {
                    continue;
                }
                let ids: Vec<u16> = ids.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
                if !ids.split(|c| *c == 0).any(|id| String::from_utf16_lossy(id).eq_ignore_ascii_case(HARDWARE_ID)) {
                    continue;
                }
                let mut id = [0u16; 256];
                SetupDiGetDeviceInstanceIdW(list.0, &data, Some(&mut id), None)
                    .map_err(|e| failed("reading the virtual display's name", &e))?;
                return Ok(Some(Device { list, data, id: text_of(id) }));
            }
        }
        Ok(None)
    }

    /// The device this program set up; nobody else's is touched.
    fn ours() -> Result<Device> {
        if !is_elevated() {
            return Err(PlatformError::Os("only an administrator may".into()));
        }
        let device = Device::find()?.ok_or(PlatformError::NotInstalled("The virtual display"))?;
        if told_folder() != Some(folder()?) {
            return Err(PlatformError::Os("the virtual display belongs to another program".into()));
        }
        Ok(device)
    }

    fn state(&self) -> State {
        let (mut status, mut problem) = (Default::default(), CM_PROB(0));
        // SAFETY: a plain query about a device in the list.
        let found = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, self.data.DevInst, 0) };
        let on = found == CR_SUCCESS && problem != CM_PROB_DISABLED && status.0 & DN_STARTED.0 != 0;
        if on { State::On } else { State::Off }
    }

    fn enable(&self) -> Result<()> {
        // SAFETY: a device in the list.
        checked("turning on the virtual display", unsafe { CM_Enable_DevNode(self.data.DevInst, 0) })
    }

    /// Also after the computer restarts.
    fn disable(&self) -> Result<()> {
        // SAFETY: a device in the list.
        checked("turning off the virtual display", unsafe {
            CM_Disable_DevNode(self.data.DevInst, CM_DISABLE_PERSIST | CM_DISABLE_UI_NOT_OK)
        })
    }

    /// The name Windows gave the driver's `.inf`, such as `oem12.inf`.
    fn installed_inf(&self) -> Option<String> {
        let mut key = [0u8; 512];
        // SAFETY: a buffer with its size, for a device in the list.
        unsafe {
            SetupDiGetDeviceRegistryPropertyW(self.list.0, &self.data, SPDRP_DRIVER, None, Some(&mut key), None)
                .ok()?;
        }
        let key = text_of(key.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)));
        let path = wide(&format!(r"SYSTEM\CurrentControlSet\Control\Class\{key}"));
        registry_text(PCWSTR(path.as_ptr()), w!("InfPath"))
    }

    fn remove(&self) -> Result<()> {
        // SAFETY: a device in the list.
        unsafe { SetupDiCallClassInstaller(DIF_REMOVE, self.list.0, Some(&self.data)) }
            .map_err(|e| failed("removing the virtual display", &e))
    }
}

fn checked(what: &str, result: CONFIGRET) -> Result<()> {
    if result == CR_SUCCESS {
        return Ok(());
    }
    // SAFETY: a table lookup.
    let code = unsafe { CM_MapCrToWin32Err(result, 0) };
    let why = HRESULT::from_win32(code).message();
    Err(PlatformError::Os(format!("{what}: {why} (configuration manager error {})", result.0)))
}

/// An arrangement of monitors.
#[derive(Clone, Default)]
struct Arrangement {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

impl Arrangement {
    fn query(which: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Self> {
        // It may change between asking how much there is and reading it.
        for _ in 0..5 {
            let (mut paths, mut modes) = (0, 0);
            // SAFETY: the arrays hold as many as the counts say.
            unsafe {
                win32("asking for the monitors", GetDisplayConfigBufferSizes(which, &mut paths, &mut modes))?;
                if paths == 0 {
                    // Every monitor is off, as in the moment between the
                    // virtual one leaving and the others coming back.
                    // Asking for no monitors is an error to Windows.
                    return Ok(Arrangement::default());
                }
                let mut out = Arrangement {
                    paths: vec![Default::default(); paths as usize],
                    modes: vec![Default::default(); modes as usize],
                };
                let read = QueryDisplayConfig(
                    which,
                    &mut paths,
                    out.paths.as_mut_ptr(),
                    &mut modes,
                    out.modes.as_mut_ptr(),
                    None,
                );
                if read == ERROR_INSUFFICIENT_BUFFER {
                    continue;
                }
                win32("asking for the monitors", read)?;
                out.paths.truncate(paths as usize);
                out.modes.truncate(modes as usize);
                return Ok(out);
            }
        }
        Err(PlatformError::Os("the monitors keep changing".into()))
    }

    fn now() -> Result<Self> {
        Self::query(QDC_ONLY_ACTIVE_PATHS)
    }

    /// Shows Windows this way, without saving it in Settings.
    fn show(&self) -> Result<()> {
        // SAFETY: slices with their lengths.
        let result = unsafe {
            SetDisplayConfig(
                Some(&self.paths),
                Some(&self.modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        win32("arranging the monitors", WIN32_ERROR(result as u32))
    }

    /// Only the monitor at `path`, in `mode`.
    fn only(mut path: DISPLAYCONFIG_PATH_INFO, mode: Mode) -> Self {
        path.flags = PATH_ACTIVE;
        path.sourceInfo.Anonymous.modeInfoIdx = 0;
        // Left to Windows, which goes by the refresh rate.
        path.targetInfo.Anonymous.modeInfoIdx = NO_MODE;
        path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL { Numerator: mode.hz, Denominator: 1 };
        path.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
        let source = DISPLAYCONFIG_MODE_INFO {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: path.sourceInfo.id,
            adapterId: path.sourceInfo.adapterId,
            Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
                sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                    width: mode.width,
                    height: mode.height,
                    pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                    position: POINTL { x: 0, y: 0 },
                },
            },
        };
        Arrangement { paths: vec![path], modes: vec![source] }
    }

    /// These monitors, as `own` says, and the one at `path`, in `mode`. If
    /// it is the main one it is at the corner everything counts from, with
    /// the others, as they are among themselves, to its right; if not, it
    /// is to theirs.
    fn with(mut self, path: DISPLAYCONFIG_PATH_INFO, mode: Mode, own: OwnMonitors) -> Self {
        let mut new = Self::only(path, mode);
        let source = |m: &DISPLAYCONFIG_MODE_INFO| {
            // SAFETY: plain numbers either way; the kind says whether they are a place.
            (m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE).then_some(unsafe { m.Anonymous.sourceMode })
        };
        // Windows allows no gaps: it touches the leftmost, or the rightmost.
        let sources = self.modes.iter().filter_map(source);
        match own {
            OwnMonitors::Off => return new,
            OwnMonitors::Secondary => {
                if let Some(first) = sources.map(|s| s.position).min_by_key(|p| (p.x, p.y)) {
                    for m in &mut self.modes {
                        if let Some(POINTL { x, y }) = source(m).map(|s| s.position) {
                            m.Anonymous.sourceMode.position =
                                POINTL { x: x - first.x + mode.width as i32, y: y - first.y };
                        }
                    }
                }
            }
            OwnMonitors::Unchanged => {
                let edge = |s: DISPLAYCONFIG_SOURCE_MODE| POINTL { x: s.position.x + s.width as i32, y: s.position.y };
                if let Some(at) = sources.map(edge).max_by_key(|p| p.x) {
                    new.modes[0].Anonymous.sourceMode.position = at;
                }
            }
        }
        // The others' paths count their modes from the start.
        new.paths[0].sourceInfo.Anonymous.modeInfoIdx = self.modes.len() as u32;
        new.paths.append(&mut self.paths);
        self.modes.append(&mut new.modes);
        Arrangement { paths: new.paths, modes: self.modes }
    }

    fn shown(&self, device: Option<&Device>) -> Vec<Shown> {
        let shown = |path: &DISPLAYCONFIG_PATH_INFO| {
            // SAFETY: queried without virtual modes, so the plain index is
            // the one that is set; the kind says which mode is.
            let source = unsafe {
                let mode = self.modes.get(path.sourceInfo.Anonymous.modeInfoIdx as usize)?;
                (mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE).then_some(mode.Anonymous.sourceMode)?
            };
            let rate = path.targetInfo.refreshRate;
            let hz = (f64::from(rate.Numerator) / f64::from(rate.Denominator.max(1))).round() as u32;
            Some(Shown {
                mode: Mode { width: source.width, height: source.height, hz },
                is_virtual: device.is_some_and(|d| belongs(path.targetInfo.adapterId, d)),
                at: (source.position.x, source.position.y),
            })
        };
        self.paths.iter().filter_map(shown).collect()
    }
}

fn win32(what: &str, result: WIN32_ERROR) -> Result<()> {
    result.ok().map_err(|e| failed(what, &e))
}

/// Lets Windows arrange the monitors by itself.
fn arrange(how: SET_DISPLAY_CONFIG_FLAGS) -> Result<()> {
    // SAFETY: no arrays, as these flags want.
    let result = unsafe { SetDisplayConfig(None, None, SDC_APPLY | how) };
    win32("arranging the monitors", WIN32_ERROR(result as u32))
}

/// Whether the display adapter `id` is `device`.
fn belongs(id: LUID, device: &Device) -> bool {
    let mut name = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: id,
            id: 0,
        },
        ..Default::default()
    };
    // SAFETY: the header says what it asks and how big it is.
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return false;
    }
    is_path_of(&text_of(name.adapterDevicePath), &device.id)
}

/// Whether `path` (`\\?\ROOT#DISPLAY#0000#{…}`) is that of the device
/// called `id` (`ROOT\DISPLAY\0000`).
fn is_path_of(path: &str, id: &str) -> bool {
    let id = format!(r"\\?\{}#", id.replace('\\', "#")).to_ascii_lowercase();
    path.to_ascii_lowercase().starts_with(&id)
}

/// Asks `look` until it has an answer, for as long as Windows may take.
/// While the monitors change, asking about them may fail: that counts only
/// when it is still so at the end.
fn wait_for<T>(mut look: impl FnMut() -> Result<Option<T>>) -> Result<Option<T>> {
    let start = Instant::now();
    loop {
        let answer = look();
        if matches!(answer, Ok(Some(_))) || start.elapsed() > NOTICED {
            return answer;
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}

pub fn state() -> Result<State> {
    let Some(device) = Device::find()? else { return Ok(State::NotInstalled) };
    let ours = super::service::log_dir().join("virtual-display");
    Ok(if told_folder() == Some(ours) { device.state() } else { State::SomeoneElses })
}

/// The monitors Windows shows its desktop on now.
pub fn shown() -> Result<Vec<Shown>> {
    Ok(Arrangement::now()?.shown(Device::find()?.as_ref()))
}

/// Installs the driver whose `.inf` this is, turned off. Windows asks the
/// person whether they trust who made it. Needs administrator.
pub fn install(inf: &Path) -> Result<()> {
    if !is_elevated() {
        return Err(PlatformError::Os("only an administrator may".into()));
    }
    if Device::find()?.is_some() || told_folder().is_some() {
        return Err(PlatformError::Os("this computer has the virtual display driver already".into()));
    }
    let inf = std::path::absolute(inf).map_err(|e| PlatformError::Os(format!("{}: {e}", inf.display())))?;
    if !inf.is_file() {
        return Err(PlatformError::Os(format!("there is no {}", inf.display())));
    }
    let dir = wide(&folder()?.display().to_string());
    write_settings(Mode { width: 1920, height: 1080, hz: 60 })?;
    // SAFETY: a string with its size in bytes, its NUL included.
    let told = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            DRIVER_KEY,
            DRIVER_FOLDER,
            REG_SZ.0,
            Some(dir.as_ptr().cast()),
            size_of_val(&dir[..]) as u32,
        )
    };
    win32("telling the driver where its settings are", told)?;
    let done = add_device(&inf).and_then(|()| {
        // Installing it turned it on.
        wait_for(|| Ok((Device::ours()?.state() == State::On).then_some(())))?;
        turn_off()
    });
    if done.is_err() {
        if let Ok(Some(device)) = Device::find() {
            let _ = device.remove();
        }
        forget_folder();
    }
    done
}

fn add_device(inf: &Path) -> Result<()> {
    let hardware = wide(HARDWARE_ID);
    // A list of one: it ends in two NULs.
    let ids: Vec<u8> = hardware.iter().chain(&[0]).flat_map(|c| c.to_le_bytes()).collect();
    let inf = wide(&inf.display().to_string());
    // SAFETY: strings end in a NUL and outlive the calls; the device is in
    // the list it was made in.
    unsafe {
        let list = SetupDiCreateDeviceInfoList(Some(&GUID_DEVCLASS_DISPLAY), None)
            .map_err(|e| failed("adding the virtual display", &e))?;
        let list = Devices(list);
        let mut data = blank();
        SetupDiCreateDeviceInfoW(
            list.0,
            w!("Display"),
            &GUID_DEVCLASS_DISPLAY,
            PCWSTR::null(),
            None,
            DICD_GENERATE_ID,
            Some(&mut data),
        )
        .and_then(|()| SetupDiSetDeviceRegistryPropertyW(list.0, &mut data, SPDRP_HARDWAREID, Some(&ids)))
        .and_then(|()| SetupDiCallClassInstaller(DIF_REGISTERDEVICE, list.0, Some(&data)))
        .map_err(|e| failed("adding the virtual display", &e))?;
        UpdateDriverForPlugAndPlayDevicesW(
            None,
            PCWSTR(hardware.as_ptr()),
            PCWSTR(inf.as_ptr()),
            UPDATEDRIVERFORPLUGANDPLAYDEVICES_FLAGS(0),
            None,
        )
        .map_err(|e| failed("installing the driver", &e))
    }
}

fn forget_folder() {
    // SAFETY: a key only the driver reads, which `install` made.
    let _ = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, DRIVER_KEY) };
}

/// Turns the display off and removes it and the driver. Needs
/// administrator.
pub fn uninstall() -> Result<()> {
    let device = Device::ours()?;
    // Its driver goes even if no monitor is there to come back on.
    let _ = turn_off();
    let inf = device.installed_inf();
    device.remove()?;
    forget_folder();
    let _ = std::fs::remove_dir_all(folder()?);
    let inf = wide(&inf.ok_or_else(|| PlatformError::Os("the driver's files weren't found".into()))?);
    // SAFETY: a string that ends in a NUL.
    unsafe { SetupUninstallOEMInfW(PCWSTR(inf.as_ptr()), SUOI_FORCEDELETE, None) }
        .ok()
        .map_err(|e| failed("removing the driver", &e))
}

/// The virtual display, showing Windows until this is dropped.
pub struct VirtualDisplay {
    before: Arrangement,
}

impl VirtualDisplay {
    /// Turns it on in `mode`, and arranges the computer's own monitors as
    /// `own` says. When that can't be, they are left as they were. Needs
    /// administrator.
    pub fn turn_on(mode: Mode, own: OwnMonitors) -> Result<Self> {
        if !mode.allowed() {
            return Err(PlatformError::Os(format!("the virtual display can't be {mode}")));
        }
        let device = Device::ours()?;
        if device.state() == State::On {
            // Left behind: it has the settings of back then.
            turn_off()?;
        }
        write_settings(mode)?;
        // From here on, dropping it puts everything back.
        let display = VirtualDisplay { before: Arrangement::now()? };
        device.enable()?;
        let path = wait_for(|| {
            let all = Arrangement::query(QDC_ALL_PATHS)?;
            Ok(all.paths.into_iter().find(|p| {
                p.targetInfo.targetAvailable.as_bool()
                    && p.sourceInfo.adapterId == p.targetInfo.adapterId
                    && belongs(p.targetInfo.adapterId, &device)
            }))
        })?
        .ok_or_else(|| PlatformError::Os("Windows didn't notice the virtual display".into()))?;
        display.before.clone().with(path, mode, own).show()?;
        let others = if own == OwnMonitors::Off { 0 } else { display.before.paths.len() };
        let mut last = Vec::new();
        let right = wait_for(|| {
            last = Arrangement::now()?.shown(Some(&device));
            Ok((shows(&last, mode, own) && last.len() == others + 1).then_some(()))
        })?;
        match right {
            Some(()) => Ok(display),
            None => Err(PlatformError::Os(format!(
                "Windows shows {last:?} instead of the virtual display at {mode} and {others} others ({own:?})"
            ))),
        }
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        if self.before.paths.is_empty() {
            // A computer with no monitor: none to wait for.
            let _ = take_away();
            return;
        }
        // The monitors first, as they were, before the virtual one leaves.
        let _ = self.before.show();
        let _ = turn_off_to(&self.before.shown(None));
    }
}

/// Turns the virtual display off, whoever turned it on, and makes sure
/// Windows is on a real monitor again. Needs administrator.
pub fn turn_off() -> Result<()> {
    turn_off_to(&[])
}

/// [`turn_off`], when the monitors were put back already: if Windows still
/// shows `wanted` afterwards, they aren't arranged again, which takes a
/// second or more.
fn turn_off_to(wanted: &[Shown]) -> Result<()> {
    let device = Device::ours()?;
    let disabled = if device.state() == State::On { device.disable() } else { Ok(()) };
    if !wanted.is_empty() && Arrangement::now().is_ok_and(|now| now.shown(Some(&device)) == wanted) {
        return disabled;
    }
    // As in Settings; and if that shows nothing, on all there are.
    for how in [SDC_USE_DATABASE_CURRENT, SDC_TOPOLOGY_EXTEND] {
        let _ = arrange(how);
        let real = wait_for(|| {
            let shown = Arrangement::now()?.shown(Some(&device));
            Ok((!shown.is_empty() && shown.iter().all(|s| !s.is_virtual)).then_some(()))
        });
        if matches!(real, Ok(Some(()))) {
            return disabled;
        }
    }
    disabled?;
    Err(PlatformError::Os("no monitor came back on".into()))
}

/// How long the display stays on while nobody watches: one who comes back
/// finds it there, with no wait. Less if someone uses this computer, unless
/// its own monitors are as always.
const KEEP: Duration = Duration::from_secs(10 * 60);
/// Input this soon after the watcher left is still the watcher's.
const LEAVING: Duration = Duration::from_secs(1);
/// How often to look whether someone uses this computer meanwhile.
const LOOK_HERE: Duration = Duration::from_millis(250);
/// How long a stream waits for others to let go of a display that has
/// another mode, before it makes do with that one.
const LET_GO: Duration = Duration::from_secs(2);
/// The longest a stream waits for the display, less than the computer
/// watching waits for an answer.
const AT_MOST: Duration = Duration::from_secs(6);

struct On {
    mode: Mode,
    own: OwnMonitors,
    /// Turns it off when dropped.
    _display: VirtualDisplay,
}

/// The one virtual display, which the streams of this program share.
struct Shared {
    on: Option<On>,
    /// Counts the times it came on: a stream of a time before lost it.
    turn: u64,
    /// The streams of this turn that someone looks at now.
    watching: usize,
    /// Since when there are none.
    unwatched: Option<Instant>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { on: None, turn: 0, watching: 0, unwatched: None });
static LET_GO_OF: Condvar = Condvar::new();

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn turn_off(&mut self) {
        self.on = None;
        // Whoever still holds it finds it gone.
        self.turn += 1;
        self.watching = 0;
        self.unwatched = None;
    }

    fn one_more(&mut self) {
        self.watching += 1;
        self.unwatched = None;
    }

    fn one_less(&mut self) {
        self.watching -= 1;
        if self.watching == 0 {
            self.unwatched = Some(Instant::now());
        }
        LET_GO_OF.notify_all();
    }
}

/// The virtual display, for a stream.
pub(crate) struct Held {
    turn: u64,
    watching: AtomicBool,
}

impl HeldDisplay for Held {
    fn monitor(&self) -> Option<usize> {
        number(&shown().ok()?)
    }

    fn watched(&self, yes: bool) {
        let mut now = shared();
        if now.turn == self.turn && self.watching.swap(yes, Ordering::SeqCst) != yes {
            if yes { now.one_more() } else { now.one_less() }
        }
    }

    fn gone(&self) -> bool {
        shared().turn != self.turn
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // It stays on for the next stream, until `keep` turns it off.
        self.watched(false);
    }
}

/// Turns the virtual display on in `mode` for a stream, this computer's
/// monitors as `own` says. While another computer watches it as it asked
/// for it, it stays that way. Needs the
/// driver, and to be the service's screen host: the service turns it off
/// if this program ends without doing so.
pub(crate) fn hold(mode: Mode, own: OwnMonitors) -> Result<Held> {
    if state()? == State::NotInstalled {
        return Err(PlatformError::NotInstalled("The virtual display"));
    }
    if !is_system() {
        return Err(PlatformError::NotInstalled("The Otherdesk service, which the virtual display needs,"));
    }
    let (done, result) = mpsc::channel();
    // On a thread of its own: Windows may take its time, and only a thread
    // on the desktop that shows may arrange the monitors.
    spawn(move || {
        super::session::follow_input_desktop();
        // Nobody waiting any more drops it.
        let _ = done.send(take(mode, own));
    })?;
    result.recv_timeout(AT_MOST).unwrap_or_else(|_| Err(PlatformError::Os("the virtual display took too long".into())))
}

fn spawn(f: impl FnOnce() + Send + 'static) -> Result<()> {
    std::thread::Builder::new()
        .name("otherdesk-virtual-display".into())
        .spawn(f)
        .map(drop)
        .map_err(|e| PlatformError::Os(format!("turning on the virtual display: {e}")))
}

fn take(mode: Mode, own: OwnMonitors) -> Result<Held> {
    let same = |on: &On| (on.mode, on.own) == (mode, own);
    let others = |s: &mut Shared| s.watching > 0 && s.on.as_ref().is_some_and(|on| !same(on));
    let (mut now, _) = LET_GO_OF.wait_timeout_while(shared(), LET_GO, others).unwrap_or_else(|e| e.into_inner());
    // Another mode, or someone changed the monitors since.
    let right = now.on.as_ref().is_some_and(same) && shown().is_ok_and(|s| shows(&s, mode, own));
    if now.watching == 0 && !right && now.on.is_some() {
        now.turn_off();
    }
    if now.on.is_none() {
        now.on = Some(On { mode, own, _display: VirtualDisplay::turn_on(mode, own)? });
        let turn = now.turn;
        if let Err(e) = spawn(move || keep(turn, own)) {
            now.turn_off();
            return Err(e);
        }
    }
    now.one_more();
    Ok(Held { turn: now.turn, watching: AtomicBool::new(true) })
}

/// Turns the display off once nobody watches it and someone uses this
/// computer, whose windows may be on a monitor they can't see, or after
/// [`KEEP`]. With `own` unchanged only then: they have their main monitor,
/// and may be using both computers in turns.
fn keep(turn: u64, own: OwnMonitors) {
    loop {
        std::thread::sleep(LOOK_HERE);
        let mut now = shared();
        if now.turn != turn {
            return;
        }
        let Some(alone) = now.unwatched.map(|t| t.elapsed()) else { continue };
        let in_the_way = own != OwnMonitors::Unchanged;
        if alone >= KEEP || (in_the_way && last_input().is_some_and(|ago| used_since_left(alone, ago))) {
            super::session::follow_input_desktop();
            now.turn_off();
            return;
        }
    }
}

/// Whether input `ago` came from someone here, when the last watcher left
/// `alone` ago.
fn used_since_left(alone: Duration, ago: Duration) -> bool {
    ago + LEAVING < alone
}

/// How long ago the mouse or keyboard of this session was last used.
fn last_input() -> Option<Duration> {
    let mut last = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: a struct with its size.
    unsafe { GetLastInputInfo(&mut last).as_bool() }
        // SAFETY: a plain call. Both count in 32 bits, and wrap around.
        .then(|| Duration::from_millis(unsafe { GetTickCount() }.wrapping_sub(last.dwTime).into()))
}

/// Turns the display off for a stream that wants this computer's own
/// monitors, unless another computer watches it. True if it was on.
pub(crate) fn let_go() -> bool {
    let watched = |s: &mut Shared| s.on.is_some() && s.watching > 0;
    let (mut now, _) = LET_GO_OF.wait_timeout_while(shared(), LET_GO, watched).unwrap_or_else(|e| e.into_inner());
    if now.on.is_none() || now.watching > 0 {
        return false;
    }
    super::session::follow_input_desktop();
    now.turn_off();
    true
}

/// Turns the virtual display off if a program that is gone left it on.
/// True when it had.
pub fn put_monitors_back() -> Result<bool> {
    if state()? != State::On {
        return Ok(false);
    }
    super::session::follow_input_desktop();
    turn_off().map(|()| true)
}

/// Only takes the display away, leaving the monitors to Windows: for the
/// service, whose session has no screen to arrange.
pub(super) fn take_away() -> Result<()> {
    Device::ours()?.disable()
}

/// Waits for the program with the id `pid` to end, `most` at the longest,
/// then turns the virtual display off if it was left on: for a second
/// program, so the monitors come back also when the first one crashes.
/// True when it had to.
pub fn guard(pid: u32, most: Duration) -> Result<bool> {
    // SAFETY: the handle is closed when dropped. When there is no such
    // program, it has ended already.
    if let Ok(process) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.map(Owned) {
        // SAFETY: a handle that is open.
        unsafe { WaitForSingleObject(process.0, u32::try_from(most.as_millis()).unwrap_or(u32::MAX - 1)) };
    }
    put_monitors_back()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_are_read_as_they_are_written() {
        let mode = Mode { width: 2880, height: 1800, hz: 120 };
        assert_eq!("2880x1800@120".parse::<Mode>().unwrap(), mode);
        assert_eq!(mode.to_string().parse::<Mode>().unwrap(), mode);
        assert_eq!("1920x1080".parse::<Mode>().unwrap(), Mode { width: 1920, height: 1080, hz: 60 });
    }

    #[test]
    fn no_mode_a_monitor_could_not_have() {
        for wrong in ["", "2880", "2880x", "x1800", "0x0@60", "2881x1800@60", "99999x1800@60", "2880x1800@0", "a"] {
            assert!(wrong.parse::<Mode>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_driver_is_told_the_mode_and_nothing_to_log() {
        let text = settings(Mode { width: 2880, height: 1800, hz: 120 });
        assert!(text.contains("<width>2880</width><height>1800</height><refresh_rate>120</refresh_rate>"));
        assert_eq!(text.matches("<resolution>").count(), 1);
        assert!(text.contains("<SendLogsThroughPipe>false<"));
    }

    #[test]
    fn a_device_is_found_by_its_whole_name() {
        let path = r"\\?\ROOT#DISPLAY#0001#{5b45201d-f2f2-4f3b-85bb-30ff1f953599}";
        assert!(is_path_of(path, r"Root\Display\0001"));
        assert!(!is_path_of(path, r"ROOT\DISPLAY\0000"));
        assert!(!is_path_of(path, r"ROOT\DISPLAY\000"));
        assert!(!is_path_of(r"\\?\PCI#VEN_10DE#4&1#{x}", r"ROOT\DISPLAY\0001"));
    }

    fn monitor(id: u32, mode: Mode, at: (i32, i32)) -> Arrangement {
        let mut path = DISPLAYCONFIG_PATH_INFO::default();
        path.sourceInfo.id = id;
        let mut one = Arrangement::only(path, mode);
        one.modes[0].Anonymous.sourceMode.position = POINTL { x: at.0, y: at.1 };
        one
    }

    /// The number of each monitor and where it is, main one or not.
    fn places(all: &Arrangement) -> Vec<(u32, (i32, i32))> {
        all.paths.iter().map(|p| p.sourceInfo.id).zip(all.shown(None).iter().map(|s| s.at)).collect()
    }

    #[test]
    fn the_own_monitors_are_as_asked() {
        let full_hd = |hz| Mode { width: 1920, height: 1080, hz };
        // The main one in the middle, the left one lower.
        let mut own = Arrangement::default();
        for (i, (hz, at)) in [(180, (0, 0)), (144, (-1920, 200)), (60, (1920, -50))].into_iter().enumerate() {
            let mut one = monitor(i as u32, full_hd(hz), at);
            one.paths[0].sourceInfo.Anonymous.modeInfoIdx = i as u32;
            own.paths.append(&mut one.paths);
            own.modes.append(&mut one.modes);
        }
        let mode = Mode { width: 2880, height: 1800, hz: 120 };
        let mut path = DISPLAYCONFIG_PATH_INFO::default();
        path.sourceInfo.id = 9;
        // What Windows would say of it, with the virtual one marked.
        let shown = |own: Arrangement, how| {
            let mut now = own.with(path, mode, how).shown(None);
            now[0].is_virtual = true;
            now
        };

        let secondary = own.clone().with(path, mode, OwnMonitors::Secondary);
        assert_eq!(places(&secondary), [(9, (0, 0)), (0, (4800, -200)), (1, (2880, 0)), (2, (6720, -250))]);
        let modes: Vec<_> = secondary.shown(None).iter().map(|s| s.mode).collect();
        assert_eq!(modes, [mode, full_hd(180), full_hd(144), full_hd(60)]);
        // Theirs stay where they were, the main one too.
        let unchanged = own.clone().with(path, mode, OwnMonitors::Unchanged);
        assert_eq!(places(&unchanged), [(9, (3840, -50)), (0, (0, 0)), (1, (-1920, 200)), (2, (1920, -50))]);
        assert_eq!(places(&own.clone().with(path, mode, OwnMonitors::Off)), [(9, (0, 0))]);

        // Each is told from the others, and which monitor to capture.
        let all = [OwnMonitors::Unchanged, OwnMonitors::Secondary, OwnMonitors::Off];
        for (how, at) in all.into_iter().zip([3, 0, 0]) {
            let now = shown(own.clone(), how);
            assert_eq!(number(&now), Some(at), "{how:?}");
            assert_eq!(now.iter().filter(|s| s.is_main()).count(), 1);
            assert!(shows(&now, mode, how) && !shows(&now, full_hd(60), how), "{how:?}");
            // With no monitor at all, it is the only one.
            let alone = shown(Arrangement::default(), how);
            assert_eq!((alone.len(), alone[0].at), (1, (0, 0)));
            assert!(shows(&alone, mode, how), "{how:?}");
        }
        assert!(!shows(&shown(own.clone(), OwnMonitors::Unchanged), mode, OwnMonitors::Secondary));
        assert!(!shows(&shown(own.clone(), OwnMonitors::Secondary), mode, OwnMonitors::Unchanged));
        assert!(!shows(&shown(own, OwnMonitors::Secondary), mode, OwnMonitors::Off));
        assert_eq!(number(&[]), None);
    }

    #[test]
    fn only_input_after_the_watcher_left_is_someone_here() {
        let s = Duration::from_secs;
        assert!(!used_since_left(s(20), s(20)), "the watcher's last");
        assert!(!used_since_left(s(20), s(3600)));
        assert!(!used_since_left(Duration::ZERO, Duration::ZERO));
        assert!(used_since_left(s(20), s(5)));
    }

    #[test]
    fn the_monitors_of_this_computer_can_be_read() {
        // None in a session without a screen, but never a failure to read
        // a mode that is there.
        if let Ok(now) = Arrangement::now() {
            assert_eq!(now.shown(None).len(), now.paths.len());
        }
    }
}
