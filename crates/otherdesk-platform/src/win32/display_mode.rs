//! Showing a monitor at another size for a while: the size a watcher's
//! screen has, when the graphics card offers it (NVIDIA DSR and AMD VSR
//! offer sizes bigger than the monitor's own). The change is dynamic:
//! Windows keeps the monitor's own size in the registry and goes back to
//! it on restart, or when we put it back.

#![allow(unsafe_code)]

use std::path::PathBuf;
use std::sync::Mutex;

use windows::Win32::Graphics::Gdi::{
    CDS_TYPE, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_INTERLACED,
    DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE,
    EnumDisplaySettingsExW,
};
use windows::core::PCWSTR;

use crate::screen::{DisplayMode, closest_mode};

/// Monitors shown at another size now, by device name, and how many
/// captures asked for it.
static CHANGED: Mutex<Vec<(Vec<u16>, usize)>> = Mutex::new(Vec::new());

/// The monitors we changed, written down in case Otherdesk ends before
/// putting them back.
fn left_over() -> PathBuf {
    std::env::temp_dir().join("otherdesk-changed-monitors.txt")
}

/// A monitor shown at another size until this is dropped.
pub(crate) struct ModeChange {
    device: Vec<u16>,
}

impl Drop for ModeChange {
    fn drop(&mut self) {
        let mut changed = CHANGED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(i) = changed.iter().position(|(d, _)| *d == self.device) else { return };
        changed[i].1 -= 1;
        if changed[i].1 == 0 {
            changed.remove(i);
            put_back(&self.device);
            write_left_over(&changed);
        }
    }
}

/// Shows monitor `device` (as DXGI names it, NUL-ended) at the size
/// closest to `most`; `None` if it is there already, offers nothing
/// better, or Windows refused.
pub(crate) fn change(device: &[u16], most: (u32, u32)) -> Option<ModeChange> {
    let device: Vec<u16> = device.iter().copied().take_while(|&c| c != 0).chain([0]).collect();
    let mut changed = CHANGED.lock().unwrap_or_else(|e| e.into_inner());
    // Another watcher has it changed already: it keeps the size it got.
    if let Some((_, n)) = changed.iter_mut().find(|(d, _)| *d == device) {
        *n += 1;
        return Some(ModeChange { device });
    }
    let current = mode(&device, ENUM_CURRENT_SETTINGS)?;
    if !upright(&current) {
        return None;
    }
    let modes: Vec<DisplayMode> = (0..)
        .map_while(|i| mode(&device, ENUM_DISPLAY_SETTINGS_MODE(i)))
        .filter(|m| m.dmBitsPerPel == 32 && !interlaced(m))
        .map(|m| as_mode(&m))
        .collect();
    let want = closest_mode(as_mode(&current), &modes, most)?;
    let mut devmode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
        dmPelsWidth: want.width,
        dmPelsHeight: want.height,
        dmDisplayFrequency: want.hz,
        ..Default::default()
    };
    // Written down first: a crash right after still gets it put back.
    changed.push((device.clone(), 1));
    write_left_over(&changed);
    // SAFETY: a NUL-ended device name and a filled-in DEVMODEW. Flags 0:
    // for now only, the registry keeps the monitor's own size.
    let result =
        unsafe { ChangeDisplaySettingsExW(PCWSTR(device.as_ptr()), Some(&raw mut devmode), None, CDS_TYPE(0), None) };
    if result != DISP_CHANGE_SUCCESSFUL {
        changed.pop();
        write_left_over(&changed);
        return None;
    }
    Some(ModeChange { device })
}

/// Puts back the monitors an Otherdesk that ended suddenly left at
/// another size. Once, when Otherdesk starts.
pub(crate) fn put_back_left_over() {
    let Ok(text) = std::fs::read_to_string(left_over()) else { return };
    let changed = CHANGED.lock().unwrap_or_else(|e| e.into_inner());
    for name in text.lines().filter(|l| !l.is_empty()) {
        let device: Vec<u16> = name.encode_utf16().chain([0]).collect();
        if !changed.iter().any(|(d, _)| *d == device) {
            put_back(&device);
        }
    }
    write_left_over(&changed);
}

fn write_left_over(changed: &[(Vec<u16>, usize)]) {
    if changed.is_empty() {
        let _ = std::fs::remove_file(left_over());
        return;
    }
    let names: Vec<String> =
        changed.iter().map(|(d, _)| String::from_utf16_lossy(&d[..d.len().saturating_sub(1)])).collect();
    let _ = std::fs::write(left_over(), names.join("\n"));
}

fn put_back(device: &[u16]) {
    // SAFETY: a NUL-ended device name; no mode and flags 0 go back to the
    // one in the registry.
    unsafe {
        ChangeDisplaySettingsExW(PCWSTR(device.as_ptr()), None, None, CDS_TYPE(0), None);
    }
}

fn mode(device: &[u16], which: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
    let mut m = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: a NUL-ended device name and a DEVMODEW with its size set.
    let ok = unsafe { EnumDisplaySettingsExW(PCWSTR(device.as_ptr()), which, &mut m, ENUM_DISPLAY_SETTINGS_FLAGS(0)) };
    ok.as_bool().then_some(m)
}

fn as_mode(m: &DEVMODEW) -> DisplayMode {
    DisplayMode { width: m.dmPelsWidth, height: m.dmPelsHeight, hz: m.dmDisplayFrequency }
}

fn interlaced(m: &DEVMODEW) -> bool {
    // SAFETY: both fields of the union are a plain u32.
    unsafe { m.Anonymous2.dmDisplayFlags & DM_INTERLACED.0 != 0 }
}

/// Not turned on its side: sizes of a turned monitor would come out
/// crosswise.
fn upright(m: &DEVMODEW) -> bool {
    // SAFETY: display modes fill in the display half of the union.
    unsafe { m.Anonymous1.Anonymous2.dmDisplayOrientation.0 == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::CDS_TEST;

    /// What each monitor here would change to for a few watchers, asking
    /// Windows whether it would take it without changing anything. Run
    /// with `cargo test -p otherdesk-platform --lib -- --ignored
    /// --nocapture what_each_monitor_would_show`.
    #[test]
    #[ignore]
    fn what_each_monitor_would_show() {
        use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
        for i in 0.. {
            let mut dd = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            // SAFETY: a DISPLAY_DEVICEW with its size set.
            if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0) }.as_bool() {
                break;
            }
            let device: Vec<u16> = dd.DeviceName.iter().copied().take_while(|&c| c != 0).chain([0]).collect();
            let Some(current) = mode(&device, ENUM_CURRENT_SETTINGS) else { continue };
            let modes: Vec<DisplayMode> = (0..)
                .map_while(|i| mode(&device, ENUM_DISPLAY_SETTINGS_MODE(i)))
                .filter(|m| m.dmBitsPerPel == 32 && !interlaced(m))
                .map(|m| as_mode(&m))
                .collect();
            let name = String::from_utf16_lossy(&device[..device.len() - 1]);
            println!("{name} at {:?}, {} modes", as_mode(&current), modes.len());
            for most in [(3840, 2400), (1920, 1200), (1280, 800)] {
                let Some(want) = closest_mode(as_mode(&current), &modes, most) else {
                    println!("  for {most:?}: stays");
                    continue;
                };
                let devmode = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
                    dmPelsWidth: want.width,
                    dmPelsHeight: want.height,
                    dmDisplayFrequency: want.hz,
                    ..Default::default()
                };
                // SAFETY: as in `change`; CDS_TEST changes nothing.
                let r = unsafe {
                    ChangeDisplaySettingsExW(PCWSTR(device.as_ptr()), Some(&raw const devmode), None, CDS_TEST, None)
                };
                println!(
                    "  for {most:?}: {want:?}, Windows says {}",
                    if r == DISP_CHANGE_SUCCESSFUL { "fine" } else { "no" }
                );
            }
        }
    }
}
