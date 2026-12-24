//! A virtual display: a monitor that exists only in Windows, so a computer
//! can be shown at the exact size and refresh rate of the screen it is
//! watched on, whatever its own monitor does.
//!
//! The driver is [Virtual Display Driver][vdd] (MIT). It has no command for
//! plugging its monitor in and out: the monitor is there for as long as the
//! driver's device is enabled, and the driver reads its display modes from
//! a file each time that happens. So turning the display on is writing the
//! mode, enabling the device and showing Windows on that monitor alone;
//! turning it off is the same backwards. The driver's own pipe, which any
//! program may write to, isn't used.
//!
//! The arrangement with only the virtual display is never saved: once its
//! device is disabled, Windows goes back to the monitors in Settings, also
//! when it was another program that disabled it because this one crashed
//! ([`guard`]).
//!
//! [vdd]: https://github.com/VirtualDrivers/Virtual-Display-Driver

#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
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
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::core::{HRESULT, PCWSTR, w};

use super::service::protected_log_dir;
use super::session::{Owned, is_elevated};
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

/// The virtual display, showing Windows by itself until this is dropped.
pub struct VirtualDisplay {
    before: Arrangement,
}

impl VirtualDisplay {
    /// Turns it on in `mode`, and the computer's own monitors off. When
    /// that can't be, they are left on. Needs administrator.
    pub fn turn_on(mode: Mode) -> Result<Self> {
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
        Arrangement::only(path, mode).show()?;
        let wanted = [Shown { mode, is_virtual: true }];
        let mut last = Vec::new();
        let right = wait_for(|| {
            last = Arrangement::now()?.shown(Some(&device));
            Ok((last == wanted).then_some(()))
        })?;
        match right {
            Some(()) => Ok(display),
            None => Err(PlatformError::Os(format!("Windows shows {last:?} instead of the virtual display at {mode}"))),
        }
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        // The monitors first, so there is one to go to when the virtual
        // one leaves.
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
            Ok(shown.iter().any(|s| !s.is_virtual).then_some(()))
        });
        if matches!(real, Ok(Some(()))) {
            return disabled;
        }
    }
    disabled?;
    Err(PlatformError::Os("no monitor came back on".into()))
}

/// How long the display stays on once no stream needs it: one that starts
/// again (another quality, a connection that dropped) finds it there.
const LINGER: Duration = Duration::from_secs(3);
/// How long a stream waits for others to let go of a display that has
/// another mode, before it makes do with that one.
const LET_GO: Duration = Duration::from_secs(2);
/// The longest a stream waits for the display, less than the computer
/// watching waits for an answer.
const AT_MOST: Duration = Duration::from_secs(6);

/// The one virtual display, which the streams of this program share.
struct Shared {
    on: Option<(Mode, VirtualDisplay)>,
    streams: usize,
    /// Counts the times a stream took it, so the wait after the last one
    /// sees that another came and went meanwhile.
    taken: u64,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { on: None, streams: 0, taken: 0 });
static LET_GO_OF: Condvar = Condvar::new();

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps the virtual display on for a stream, until dropped.
pub(crate) struct Held(());

impl Drop for Held {
    fn drop(&mut self) {
        let mut now = shared();
        now.streams -= 1;
        LET_GO_OF.notify_all();
        if now.streams > 0 {
            return;
        }
        let taken = now.taken;
        drop(now);
        let off = move || {
            std::thread::sleep(LINGER);
            let mut now = shared();
            if now.streams == 0 && now.taken == taken {
                super::session::follow_input_desktop();
                now.on = None;
            }
        };
        if std::thread::Builder::new().name("otherdesk-virtual-display".into()).spawn(off).is_err() {
            shared().on = None;
        }
    }
}

/// Turns the virtual display on in `mode` for a stream. While another
/// computer watches it in a mode of its own, that one stays. Needs the
/// driver, and to be the service's screen host: nobody else may.
pub(crate) fn hold(mode: Mode) -> Result<Held> {
    if state()? == State::NotInstalled {
        return Err(PlatformError::NotInstalled("The virtual display"));
    }
    if !is_elevated() {
        return Err(PlatformError::NotInstalled("The Otherdesk service, which the virtual display needs,"));
    }
    let (done, result) = mpsc::channel();
    // On a thread of its own: Windows may take its time, and only a thread
    // on the desktop that shows may arrange the monitors.
    std::thread::Builder::new()
        .name("otherdesk-virtual-display".into())
        .spawn(move || {
            super::session::follow_input_desktop();
            // Nobody waiting any more drops it, which turns it off.
            let _ = done.send(take(mode));
        })
        .map_err(|e| PlatformError::Os(format!("turning on the virtual display: {e}")))?;
    result.recv_timeout(AT_MOST).unwrap_or_else(|_| Err(PlatformError::Os("the virtual display took too long".into())))
}

fn take(mode: Mode) -> Result<Held> {
    let other = |s: &mut Shared| s.streams > 0 && s.on.as_ref().is_some_and(|(m, _)| *m != mode);
    let (mut now, _) = LET_GO_OF.wait_timeout_while(shared(), LET_GO, other).unwrap_or_else(|e| e.into_inner());
    // Another mode, or someone turned it off behind this program's back.
    if now.streams == 0 && (now.on.as_ref().is_some_and(|(m, _)| *m != mode) || state()? != State::On) {
        now.on = None;
    }
    if now.on.is_none() {
        now.on = Some((mode, VirtualDisplay::turn_on(mode)?));
    }
    now.streams += 1;
    now.taken += 1;
    Ok(Held(()))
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

    #[test]
    fn the_monitors_of_this_computer_can_be_read() {
        // None in a session without a screen, but never a failure to read
        // a mode that is there.
        if let Ok(now) = Arrangement::now() {
            assert_eq!(now.shown(None).len(), now.paths.len());
        }
    }
}
