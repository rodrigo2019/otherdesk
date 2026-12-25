//! Capturing the main screen with Desktop Duplication, the API Windows
//! offers for screen sharing: the GPU hands over each new picture of the
//! desktop. The mouse pointer isn't in it, so it is drawn on afterwards.
//!
//! A monitor in HDR is composed by Windows in 16-bit floating point
//! (scRGB, where 1.0 is 80 nits and ordinary windows sit at the "SDR
//! content brightness" chosen in Settings). Asked for 8 bits, Windows just
//! clips those values, which washes everything out; so the picture is
//! taken as it is and brought back to ordinary sRGB here, with ordinary
//! windows exactly as they would look on a monitor without HDR.
//!
//! While someone watches, the monitor can also be switched to the display
//! mode that suits the watcher's screen best (see [`ModeChange`]): one of
//! its shape, so the picture fills it with no black bars, and about the
//! size the monitor had, so the desktop and its scale stay as they were.

#![allow(unsafe_code)]

mod awake;
mod cursor;
pub(super) mod video;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig,
};
use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, ERROR_SUCCESS, HMODULE, POINT, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION,
    DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CDS_FULLSCREEN, CDS_TYPE, ChangeDisplaySettingsExW,
    CreateCompatibleDC, CreateDIBSection, DEVMODEW, DIB_RGB_COLORS, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY,
    DM_PELSHEIGHT, DM_PELSWIDTH, DMDO_DEFAULT, DeleteDC, DeleteObject, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsExW, GdiFlush, GetDC, GetObjectW,
    HALFTONE, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows::Win32::System::Performance::QueryPerformanceFrequency;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR, HICON, ICONINFO,
    IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW,
    IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, LoadCursorW,
};
use windows::core::Interface;
use windows::core::PCWSTR;

use super::codec::{GpuFrame, video_device};
use crate::Result;
use crate::clipboard::os_error;
use crate::screen::{Capture, Frame, Monitor, PointerShape, PointerTrail, ScreenArea, VideoFrame, fit, threads};

/// How often the SDR content brightness of a monitor in HDR is looked up
/// again, in case it was changed in Settings.
const WHITE_EVERY: Duration = Duration::from_secs(2);

/// A monitor's name to GDI (`\\.\DISPLAY1`), ending in zeros.
type GdiName = [u16; 32];

/// How long a monitor is away before the main one is captured instead: a
/// display mode or a cable changing takes it away for a moment.
const GONE_AFTER: Duration = Duration::from_secs(2);

const LOCKED: &str = "the screen is locked";
const NO_MONITOR: &str = "no monitor is connected or turned on";
const NO_PICTURE: &str = "Windows isn't giving a picture of the screen right now";

/// What to tell the watcher when the screen can't be captured for `e`.
fn why(e: &windows::core::Error) -> &'static str {
    match e.code() {
        // Windows keeps the lock screen and UAC prompts to itself.
        E_ACCESSDENIED => LOCKED,
        DXGI_ERROR_NOT_FOUND => NO_MONITOR,
        _ => NO_PICTURE,
    }
}

/// Which of the monitors there are at `time`, by name and place, to
/// capture after `wanted`: the same one or, once it was away for long, the
/// main one. `away_since` is kept from one look to the next. While there
/// are no monitors at all it doesn't count: they may come back one by one.
fn still_there(
    now: &[(GdiName, RECT)],
    wanted: &GdiName,
    away_since: &mut Option<Instant>,
    time: Instant,
) -> windows::core::Result<usize> {
    let since = away_since.take();
    if let Some(i) = now.iter().position(|(name, _)| name == wanted) {
        return Ok(i);
    }
    if now.is_empty() {
        return Err(DXGI_ERROR_NOT_FOUND.into());
    }
    let since = since.unwrap_or(time);
    if time.duration_since(since) < GONE_AFTER {
        *away_since = Some(since);
        return Err(DXGI_ERROR_ACCESS_LOST.into());
    }
    Ok(main_of(now.iter().map(|(_, r)| r)))
}

/// Which of the monitors at these places is the main one.
fn main_of<'a>(mut places: impl Iterator<Item = &'a RECT>) -> usize {
    places.position(|r| (r.left, r.top) == (0, 0)).unwrap_or(0)
}

pub(crate) struct DesktopCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    /// The monitor's GDI name (`\\.\DISPLAY1`), for its display modes.
    gdi_name: GdiName,
    /// What the duplication hands over: 8-bit BGRA, or 16-bit floating
    /// point while the monitor is in HDR.
    format: DXGI_FORMAT,
    /// How HDR pictures are brought back to sRGB, while in HDR.
    tonemap: Option<Tonemap>,
    /// The display mode chosen for the watcher, put back when this ends.
    mode_change: Option<ModeChange>,
    /// Where the screen starts on the desktop, for placing the pointer.
    origin: POINT,
    dup: Option<IDXGIOutputDuplication>,
    refresh: Option<u32>,
    last_tick: Option<i64>,
    interval: Option<Duration>,
    rotation: DXGI_MODE_ROTATION,
    gpu_requested: bool,
    shared_device: bool,
    /// Private copy: the duplication's own surface expires at ReleaseFrame.
    desktop: Option<ID3D11Texture2D>,
    overlay: Option<cursor::Overlay>,
    processor: Option<video::Processor>,
    pool: Vec<(ID3D11Texture2D, Arc<()>)>,
    failed_target: Option<((u32, u32), Option<HCURSOR>)>,
    conversion: Option<Duration>,
    /// No staging/Map or CPU composition unless the consumer needs BGRA.
    dirty: bool,
    composed: bool,
    staging: Option<ID3D11Texture2D>,
    /// The desktop as last captured, without the pointer.
    clean: Vec<u8>,
    canvas: Option<Canvas>,
    frame: Option<Frame>,
    /// The pointer drawn on the last frame, to notice it moved.
    pointer: Option<(HCURSOR, POINT)>,
    /// Where the watcher put the pointer lately.
    put_at: PointerTrail,
    /// Whether Windows draws the pointer into the picture itself.
    drawn_in: DrawnIn,
    /// Keeps the computer and its monitors on while this captures.
    _awake: Option<awake::KeepAwake>,
    /// The pointer the watcher shows, while it is left out of the picture.
    stand_in: Option<PointerShape>,
    /// The real pointer shows where the watcher put it.
    follows: bool,
    hotspot: Option<(HCURSOR, POINT)>,
    retry_at: Option<Instant>,
    /// Until when the monitor is still switching to the mode chosen for
    /// the watcher: not "locked" while its picture is away for that.
    settling: Option<Instant>,
    /// Since when the monitor captured isn't among those there are, while
    /// there are any.
    away_since: Option<Instant>,
    /// Why there is no picture, once it was tried again.
    unavailable: Option<&'static str>,
    /// Every monitor, and which of them this captures.
    monitors: Vec<Monitor>,
    /// Their GDI names, in the same order, to find them again after a
    /// display mode changed their sizes and places.
    monitor_names: Vec<GdiName>,
    showing: usize,
    area: ScreenArea,
}

// SAFETY: private capture resources and GDI handles are used by one thread
// at a time. The codec enables D3D11 multithread protection before sharing.
unsafe impl Send for DesktopCapture {}

fn capture_device(adapter: &IDXGIAdapter1) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext, bool)> {
    // SAFETY: duplication requires a device on this exact adapter. Never
    // submit a texture from another adapter to the encoder's device manager.
    unsafe {
        if let Ok(device) = video_device()
            && let Ok(dxgi) = device.cast::<IDXGIDevice>()
            && let Ok(shared) = dxgi.GetAdapter().and_then(|adapter| adapter.GetDesc())
            && shared.AdapterLuid == adapter.GetDesc()?.AdapterLuid
            && let Ok(context) = device.GetImmediateContext()
        {
            return Ok((device, context, true));
        }
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        Ok((device.ok_or(E_FAIL)?, context.ok_or(E_FAIL)?, false))
    }
}

impl DesktopCapture {
    /// Captures monitor `monitor` (left to right), or the main one. The
    /// thread that calls this is made DPI-aware, so sizes and pointer
    /// positions are in real pixels.
    pub fn new(monitor: Option<usize>) -> Result<Self> {
        fn fail(e: impl std::fmt::Display) -> crate::PlatformError {
            os_error("capturing the screen", e)
        }
        // SAFETY: plain calls into D3D and DXGI with valid out-pointers.
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            // Running as SYSTEM, the lock and sign-in screens can be
            // captured too, from their own desktop.
            super::session::follow_input_desktop();
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(fail)?;
            let mut all = outputs(&factory);
            let main = main_of(all.iter().map(|(_, _, r)| r));
            let showing = monitor.filter(|&i| i < all.len()).unwrap_or(main);
            let monitors = all.iter().enumerate().map(|(i, (_, _, r))| monitor_at(r, i == main)).collect();
            let monitor_names = all.iter().map(|(_, o, _)| gdi_name(o)).collect();
            if all.is_empty() {
                return Err(fail(NO_MONITOR));
            }
            let (adapter, output, r) = all.swap_remove(showing);
            let gdi_name = gdi_name(&output);
            let origin = POINT { x: r.left, y: r.top };
            let area = ScreenArea {
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(1) as u32,
                height: (r.bottom - r.top).max(1) as u32,
            };
            let (device, context, shared_device) = capture_device(&adapter).map_err(fail)?;
            let mut capture = DesktopCapture {
                device,
                context,
                shared_device,
                output,
                gdi_name,
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                tonemap: None,
                mode_change: None,
                origin,
                dup: None,
                refresh: current_hz(&gdi_name),
                last_tick: None,
                interval: None,
                rotation: DXGI_MODE_ROTATION::default(),
                gpu_requested: false,
                desktop: None,
                overlay: None,
                processor: None,
                pool: Vec::new(),
                failed_target: None,
                conversion: None,
                dirty: false,
                composed: false,
                staging: None,
                clean: Vec::new(),
                canvas: None,
                frame: None,
                pointer: None,
                put_at: PointerTrail::default(),
                drawn_in: DrawnIn::default(),
                _awake: awake::KeepAwake::new(),
                stand_in: None,
                follows: true,
                hotspot: None,
                retry_at: None,
                settling: None,
                away_since: None,
                unavailable: None,
                monitors,
                monitor_names,
                showing,
                area,
            };
            // Locked or on a UAC prompt: `next` keeps trying.
            if let Err(e) = capture.duplicate() {
                if e.code() != E_ACCESSDENIED {
                    return Err(fail(e));
                }
                capture.unavailable = Some(why(&e));
                capture.retry_at = Some(Instant::now());
            }
            Ok(capture)
        }
    }

    /// Finds the monitor again after its picture was lost: an output from
    /// before the monitors changed may never work again. Goes on to the
    /// main monitor when this one is gone (unplugged, its lid closed).
    fn find_output(&mut self) -> windows::core::Result<()> {
        // SAFETY: as in `new`.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut all = outputs(&factory);
            let now: Vec<(GdiName, RECT)> = all.iter().map(|(_, o, r)| (gdi_name(o), *r)).collect();
            let showing = still_there(&now, &self.gdi_name, &mut self.away_since, Instant::now())?;
            let (adapter, output, _) = all.swap_remove(showing);
            // Only a device of the monitor's own adapter can capture it.
            let ours = self.device.cast::<IDXGIDevice>().and_then(|d| d.GetAdapter()?.GetDesc()).map(|d| d.AdapterLuid);
            if self.device.GetDeviceRemovedReason().is_err() || ours.ok() != Some(adapter.GetDesc()?.AdapterLuid) {
                (self.device, self.context, self.shared_device) = capture_device(&adapter)?;
            }
            self.output = output;
            if now[showing].0 != self.gdi_name {
                // The mode chosen for the watcher was the other's.
                self.mode_change = None;
                self.gdi_name = now[showing].0;
            }
            let main = main_of(now.iter().map(|m| &m.1));
            self.monitors = now.iter().enumerate().map(|(i, (_, r))| monitor_at(r, i == main)).collect();
            self.monitor_names = now.iter().map(|m| m.0).collect();
            self.showing = showing;
            Ok(())
        }
    }

    fn duplicate(&mut self) -> windows::core::Result<()> {
        // SAFETY: as in `new`.
        unsafe {
            let dup = self.duplicate_output()?;
            let desc = dup.GetDesc();
            let mode = desc.ModeDesc;
            self.rotation = desc.Rotation;
            self.last_tick = None;
            self.refresh = rounded_hz(mode.RefreshRate.Numerator, mode.RefreshRate.Denominator)
                .or_else(|| current_hz(&self.gdi_name));
            let format = if mode.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                let white = sdr_white_nits(&self.gdi_name);
                if self.tonemap.as_ref().is_none_or(|t| t.white != white) {
                    self.tonemap = Some(Tonemap::new(white));
                }
            } else {
                self.tonemap = None;
            }
            self.format = format;
            self.desktop = None;
            self.overlay = None;
            self.processor = None;
            self.pool.clear();
            self.failed_target = None;
            self.staging = None;
            self.clean.clear();
            self.canvas = None;
            self.frame = None;
            self.pointer = None;
            self.drawn_in = DrawnIn::default();
            self.composed = false;
            self.dirty = false;
            // The monitor may have changed size (its display mode did) or
            // place since the last duplication.
            let r = self.output.GetDesc()?.DesktopCoordinates;
            self.origin = POINT { x: r.left, y: r.top };
            self.area = ScreenArea {
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(1) as u32,
                height: (r.bottom - r.top).max(1) as u32,
            };
            if let Some(m) = self.monitors.get_mut(self.showing) {
                m.width = u16::try_from(self.area.width).unwrap_or(u16::MAX);
                m.height = u16::try_from(self.area.height).unwrap_or(u16::MAX);
                m.place = Some((r.left, r.top));
            }
            // Windows moves the others to keep them touching it.
            self.replace_monitors();
            self.dup = Some(dup);
            Ok(())
        }
    }

    /// Duplicates the monitor, in floating point while it is in HDR: the
    /// 8 bits Windows gives otherwise are clipped, and look washed out.
    fn duplicate_output(&self) -> windows::core::Result<IDXGIOutputDuplication> {
        // SAFETY: as in `new`.
        unsafe {
            if let Ok(output) = self.output.cast::<IDXGIOutput5>() {
                // DXGI picks the first of these that suits the desktop:
                // floating point only while it is in HDR.
                let formats = [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
                match output.DuplicateOutput1(&self.device, 0, &formats) {
                    Ok(dup) => return Ok(dup),
                    Err(e) if e.code() == E_ACCESSDENIED => return Err(e),
                    // Older Windows, or a thread that isn't DPI-aware.
                    Err(_) => {}
                }
            }
            self.output.DuplicateOutput(&self.device)
        }
    }

    fn surface(&self, size: (u32, u32), format: DXGI_FORMAT, staging: bool) -> windows::core::Result<ID3D11Texture2D> {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        if staging {
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        } else {
            desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        }
        let mut texture = None;
        // SAFETY: valid descriptor and output slot, no initial contents.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture))? };
        texture.ok_or_else(|| E_FAIL.into())
    }

    fn stage(&mut self, texture: &ID3D11Texture2D) -> windows::core::Result<()> {
        // SAFETY: the private staging surface matches the source's format
        // and native (unrotated) dimensions for this duplication.
        unsafe {
            if self.staging.is_none() {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                self.staging = Some(self.surface((desc.Width, desc.Height), desc.Format, true)?);
            }
            self.context.CopyResource(self.staging.as_ref().unwrap(), texture);
        }
        Ok(())
    }

    /// Keep one clean picture for cursor-only updates and still-frame retries.
    fn acquire(&mut self, timeout: Duration) -> windows::core::Result<bool> {
        let Some(dup) = self.dup.clone() else { return Ok(false) };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: valid out-pointers; every acquired frame is released.
        unsafe {
            if let Err(e) = dup.AcquireNextFrame(ms, &mut info, &mut resource) {
                return if e.code() == DXGI_ERROR_WAIT_TIMEOUT { Ok(false) } else { Err(e) };
            }
            // Zero when only the pointer moved.
            let present = info.LastPresentTime != 0;
            if info.LastMouseUpdateTime != 0 {
                self.drawn_in.told(info.PointerPosition.Visible.as_bool());
            }
            self.drawn_in.pictures += u32::from(present);
            let copied = (|| -> windows::core::Result<()> {
                if present {
                    let texture: ID3D11Texture2D = resource.as_ref().ok_or(E_FAIL)?.cast()?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut desc);
                    let size = (desc.Width, desc.Height);
                    if oriented(size, self.rotation) != (self.area.width, self.area.height)
                        || desc.Format != self.format
                    {
                        return Err(DXGI_ERROR_ACCESS_LOST.into());
                    }
                    if self.gpu_requested && self.shared_device && self.tonemap.is_none() && !rotated(self.rotation) {
                        if self.desktop.is_none() {
                            self.desktop = self.surface(size, self.format, false).ok();
                        }
                    } else {
                        self.desktop = None;
                    }
                    if let Some(desktop) = &self.desktop {
                        self.context.CopyResource(desktop, &texture);
                    } else {
                        self.stage(&texture)?;
                    }
                    self.dirty = true;
                    self.composed = false;
                }
                Ok(())
            })();
            dup.ReleaseFrame()?;
            copied?;
            if present {
                self.interval = picture_interval(&mut self.last_tick, info.LastPresentTime);
            }
            Ok(present)
        }
    }

    fn read_staging(&mut self) -> windows::core::Result<()> {
        let staging = self.staging.as_ref().expect("staged before mapping");
        let (width, height) = oriented((self.area.width, self.area.height), self.rotation);
        let row = width as usize * 4;
        self.clean.resize(row * height as usize, 0);
        let frame = self.frame.get_or_insert_with(|| Frame::new(self.area.width, self.area.height));
        let pixels = if rotated(self.rotation) { &mut frame.bgra } else { &mut self.clean };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the mapped texture is `height` rows of `RowPitch` bytes.
        unsafe {
            self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let src = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * height as usize);
            match &self.tonemap {
                Some(tonemap) => tonemap.convert(src, pitch, width as usize, pixels),
                None => {
                    for (y, dst) in pixels.chunks_exact_mut(row).enumerate() {
                        let start = y * pitch;
                        dst.copy_from_slice(&src[start..start + row]);
                    }
                }
            }
            self.context.Unmap(staging, 0);
        }
        if rotated(self.rotation) {
            rotate(&frame.bgra, &mut self.clean, width as usize, height as usize, self.rotation);
        }
        self.dirty = false;
        Ok(())
    }

    /// Whether the pointer at `at` (on the desktop) is where the watcher
    /// put it lately. Looks at the trail as it is now: the watcher goes on
    /// moving it while this waits for a picture.
    fn put_there(&self, at: POINT) -> bool {
        let (x, y) = (i64::from(at.x - self.origin.x), i64::from(at.y - self.origin.y));
        self.put_at.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(px, py)| {
            // How SendInput spreads 0 to 65535 over the screen's pixels.
            let px = i64::from(px) * i64::from(self.area.width) / 65536;
            let py = i64::from(py) * i64::from(self.area.height) / 65536;
            (px - x).abs() <= 2 && (py - y).abs() <= 2
        })
    }

    /// The pointer as it is now, if it is showing.
    fn current_pointer(&self) -> Option<(HCURSOR, POINT)> {
        let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        // SAFETY: `info` has its size filled in.
        unsafe { GetCursorInfo(&mut info).ok()? };
        (info.flags == CURSOR_SHOWING && !info.hCursor.is_invalid()).then_some((info.hCursor, info.ptScreenPos))
    }

    fn nv12(&mut self, target: (u32, u32)) -> windows::core::Result<GpuFrame> {
        let source = (self.area.width, self.area.height);
        if self.processor.as_ref().is_none_or(|p| p.target != target) {
            self.processor = Some(video::Processor::new(&self.device, source, target, video::Conversion::ToNv12)?);
            self.pool.clear();
        }
        // All holders, including a still-picture retry and any encoder queue,
        // must have released the lease before this surface can be written again.
        let (texture, lease) = match self.pool.iter().find(|(_, lease)| Arc::strong_count(lease) == 1) {
            Some(pair) => pair.clone(),
            None => {
                let pair = (self.surface(target, DXGI_FORMAT_NV12, false)?, Arc::new(()));
                if self.pool.len() < 4 {
                    self.pool.push(pair.clone());
                }
                pair
            }
        };
        let desktop = self.desktop.as_ref().unwrap();
        let blit = || self.processor.as_ref().unwrap().blit(desktop, 0, &texture);
        if let Some((cursor, at)) = self.pointer {
            if self.overlay.is_none() {
                self.overlay = Some(cursor::Overlay::new(&self.device)?);
            }
            let local = POINT { x: at.x - self.origin.x, y: at.y - self.origin.y };
            self.overlay.as_mut().unwrap().draw(desktop, cursor, local, blit)?;
        } else {
            blit()?;
        }
        Ok(GpuFrame::new(texture, 0, target.0, target.1).with_lease(lease))
    }

    fn compose(&mut self) -> windows::core::Result<()> {
        if self.dirty {
            if let Some(desktop) = self.desktop.clone() {
                self.stage(&desktop)?;
            }
            self.read_staging()?;
        }
        let frame = self.frame.as_mut().expect("read before composition");
        let Some((cursor, at)) = self.pointer else {
            frame.bgra.copy_from_slice(&self.clean);
            self.composed = true;
            return Ok(());
        };
        if self.canvas.is_none() {
            self.canvas = Some(Canvas::new(frame.width, frame.height)?);
        }
        let canvas = self.canvas.as_mut().unwrap();
        canvas.pixels().copy_from_slice(&self.clean);
        let hotspot = match self.hotspot {
            Some((c, h)) if c == cursor => h,
            _ => {
                let h = icon_info(cursor).0;
                self.hotspot = Some((cursor, h));
                h
            }
        };
        // SAFETY: draws a valid cursor on our own DIB.
        unsafe {
            let _ = DrawIconEx(
                canvas.dc,
                at.x - self.origin.x - hotspot.x,
                at.y - self.origin.y - hotspot.y,
                HICON(cursor.0),
                0,
                0,
                0,
                None,
                DI_NORMAL,
            );
            let _ = GdiFlush();
        }
        frame.bgra.copy_from_slice(canvas.pixels());
        self.composed = true;
        Ok(())
    }
}

impl Capture for DesktopCapture {
    fn set_gpu(&mut self, enabled: bool) {
        self.gpu_requested = enabled;
    }

    fn size(&self) -> Option<(u32, u32)> {
        (self.dup.is_some() && (self.dirty || self.frame.is_some())).then_some((self.area.width, self.area.height))
    }

    fn texture(&mut self, width: u32, height: u32) -> Option<VideoFrame> {
        self.conversion = None;
        let target = (width, height);
        let key = (target, self.pointer.map(|(cursor, _)| cursor));
        if !self.gpu_requested
            || self.dup.is_none()
            || self.desktop.is_none()
            || self.failed_target == Some(key)
            || width == 0
            || height == 0
            || (width | height) & 1 != 0
        {
            return None;
        }
        let start = Instant::now();
        match self.nv12(target) {
            Ok(frame) => {
                // Host submission time, not a GPU completion fence.
                self.conversion = Some(start.elapsed());
                Some(VideoFrame::Gpu(frame))
            }
            Err(e) => {
                self.failed_target = Some(key);
                eprintln!("otherdesk: GPU NV12 conversion unavailable at {width}x{height}, using CPU: {e}");
                None
            }
        }
    }

    fn conversion_time(&self) -> Option<Duration> {
        self.conversion
    }

    fn refresh_hz(&self) -> Option<u32> {
        self.refresh
    }

    fn frame_interval(&self) -> Option<Duration> {
        self.interval
    }

    fn cpu_frame(&mut self) -> Option<&Frame> {
        self.size()?;
        if !self.composed && self.compose().is_err() {
            self.dup = None;
            return None;
        }
        self.frame()
    }

    fn next(&mut self, timeout: Duration) -> Result<bool> {
        self.conversion = None;
        self.interval = None;
        if self.dup.is_none() {
            // Lost to the lock screen, UAC or a display change: try again
            // now and then until it comes back.
            if self.retry_at.is_some_and(|t| Instant::now() < t) {
                std::thread::sleep(timeout.min(Duration::from_millis(100)));
                return Ok(false);
            }
            // The lock screen or a UAC prompt took over, or went: follow
            // it, if this program may.
            super::session::follow_input_desktop();
            if let Err(e) = self.find_output().and_then(|()| self.duplicate()) {
                self.unavailable = Some(why(&e));
                self.retry_at = Some(Instant::now() + Duration::from_millis(500));
                return Ok(false);
            }
            self.unavailable = None;
        }
        if let Some(t) = &mut self.tonemap
            && t.checked.elapsed() > WHITE_EVERY
        {
            let white = sdr_white_nits(&self.gdi_name);
            if white == t.white {
                t.checked = Instant::now();
            } else {
                *t = Tonemap::new(white);
            }
        }
        let desktop_changed = match self.acquire(timeout) {
            Ok(changed) => changed,
            // SAFETY: only queries the device's current removal status.
            Err(e)
                if e.code() == DXGI_ERROR_ACCESS_LOST || unsafe { self.device.GetDeviceRemovedReason().is_err() } =>
            {
                self.dup = None;
                return Ok(false);
            }
            Err(e) => {
                self.dup = None;
                return Err(os_error("capturing the screen", e));
            }
        };
        let pointer = self.current_pointer();
        // Where the watcher put it, with a shape it has too: it shows its
        // own there, so leave it out.
        self.follows = pointer.is_some_and(|(_, at)| self.put_there(at));
        let here = pointer.map(|(_, at)| (at.x - self.origin.x, at.y - self.origin.y));
        let on_it = |&(x, y): &(i32, i32)| {
            (0..self.area.width as i32).contains(&x) && (0..self.area.height as i32).contains(&y)
        };
        let drawn_in = self.drawn_in.look(here.filter(on_it));
        // In the picture already: another, here or there, would be a second.
        self.stand_in = pointer.filter(|_| self.follows && !drawn_in).and_then(|(cursor, _)| shape_of(cursor));
        let pointer = pointer.filter(|_| self.stand_in.is_none() && !drawn_in);
        if !desktop_changed && (pointer == self.pointer || self.size().is_none()) {
            return Ok(false);
        }
        self.pointer = pointer;
        self.composed = false;
        if (self.desktop.is_none() || !self.gpu_requested)
            && let Err(e) = self.compose()
        {
            self.dup = None;
            // SAFETY: only queries the device's current removal status.
            if unsafe { self.device.GetDeviceRemovedReason().is_err() } {
                return Ok(false);
            }
            return Err(os_error("reading the screen", e));
        }
        Ok(true)
    }

    fn pointer_put_at(&mut self, trail: &PointerTrail) {
        self.put_at = trail.clone();
    }

    fn match_screen(&mut self, screen: (u32, u32)) {
        if self.mode_change.is_some() {
            return;
        }
        self.mode_change = ModeChange::to_suit(&self.gdi_name, screen);
        if self.mode_change.is_some() {
            // The duplication ends with the old mode: start a new one,
            // at the new size, right away.
            self.dup = None;
            self.retry_at = None;
            self.settling = Some(Instant::now() + Duration::from_secs(3));
        }
    }

    fn stand_in_pointer(&self) -> Option<PointerShape> {
        self.stand_in
    }

    fn pointer_follows(&self) -> bool {
        self.follows
    }

    fn monitors(&self) -> Vec<Monitor> {
        self.monitors.clone()
    }

    fn showing(&self) -> usize {
        self.showing
    }

    fn area(&self) -> Option<ScreenArea> {
        Some(self.area)
    }

    fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref().filter(|_| self.composed && self.dup.is_some())
    }

    fn unavailable(&self) -> Option<&str> {
        let settling = self.settling.is_some_and(|t| Instant::now() < t);
        // Just lost, the next try tells whether it is back and, if not, why.
        self.unavailable.filter(|_| self.dup.is_none() && !settling)
    }
}

/// LastPresentTime is a QPC timestamp, independent of when our thread woke.
/// If DXGI coalesced updates this is the gap between the pictures we got.
fn picture_interval(last: &mut Option<i64>, tick: i64) -> Option<Duration> {
    if tick <= 0 {
        return None;
    }
    let elapsed = tick.checked_sub(last.replace(tick)?)?;
    let mut frequency = 0;
    // SAFETY: a valid out-pointer for the performance counter frequency.
    unsafe { QueryPerformanceFrequency(&mut frequency).ok()? };
    (elapsed > 0 && frequency > 0).then(|| Duration::from_secs_f64(elapsed as f64 / frequency as f64))
}

fn rotated(rotation: DXGI_MODE_ROTATION) -> bool {
    matches!(rotation, DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE180 | DXGI_MODE_ROTATION_ROTATE270)
}

fn oriented((w, h): (u32, u32), rotation: DXGI_MODE_ROTATION) -> (u32, u32) {
    match rotation {
        DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (h, w),
        _ => (w, h),
    }
}

/// DXGI duplicates an unrotated surface even for portrait monitors. Turn
/// its pixels before composing the pointer in logical monitor coordinates.
fn rotate(src: &[u8], dst: &mut [u8], w: usize, h: usize, rotation: DXGI_MODE_ROTATION) {
    let dst = dst.as_chunks_mut::<4>().0;
    for (i, &pixel) in src.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i % w, i / w);
        let index = match rotation {
            DXGI_MODE_ROTATION_ROTATE90 => x * h + h - 1 - y,
            DXGI_MODE_ROTATION_ROTATE180 => w * h - 1 - i,
            DXGI_MODE_ROTATION_ROTATE270 => (w - 1 - x) * h + y,
            _ => i,
        };
        dst[index] = pixel;
    }
}

/// Tells whether Windows draws the pointer into the picture itself, as it
/// does with pointer trails on, or on a monitor (a virtual one, say) that
/// can't show it apart. Desktop Duplication then says nothing of the
/// pointer, however much it moves; otherwise it tells of every move.
#[derive(Default)]
struct DrawnIn {
    /// Pictures that came since the last look.
    pictures: u32,
    /// Where the pointer was at the last look.
    at: Option<(i32, i32)>,
    /// Moves in a row that came with a picture and weren't told of.
    untold: u32,
    yes: bool,
}

impl DrawnIn {
    /// So many aren't a move Windows is only late to tell of.
    const SURE: u32 = 5;

    /// Windows told of the pointer, and whether it shows apart from the
    /// picture.
    fn told(&mut self, apart: bool) {
        self.untold = 0;
        if apart {
            self.yes = false;
        }
    }

    /// The pointer is at `at` on this monitor now, if it is on it. True
    /// while it is drawn in.
    fn look(&mut self, at: Option<(i32, i32)>) -> bool {
        let came = std::mem::take(&mut self.pictures) > 0;
        let moved = at.is_some() && self.at.is_some() && at != self.at;
        if came && moved {
            self.untold += 1;
            self.yes |= self.untold >= Self::SURE;
        }
        if came || !moved {
            self.at = at;
        }
        self.yes && at.is_some()
    }
}

/// Which standard pointer `cursor` is, if it is one. Windows shares the
/// standard pointers between programs, so their handles are the same as
/// the ones we load.
fn shape_of(cursor: HCURSOR) -> Option<PointerShape> {
    use std::sync::OnceLock;
    static SHAPES: OnceLock<Vec<(isize, PointerShape)>> = OnceLock::new();
    let shapes = SHAPES.get_or_init(|| {
        let ids: [(PCWSTR, PointerShape); 13] = [
            (IDC_ARROW, PointerShape::Arrow),
            (IDC_IBEAM, PointerShape::Text),
            (IDC_HAND, PointerShape::Hand),
            (IDC_WAIT, PointerShape::Wait),
            (IDC_APPSTARTING, PointerShape::Busy),
            (IDC_CROSS, PointerShape::Cross),
            (IDC_SIZENS, PointerShape::ResizeUpDown),
            (IDC_SIZEWE, PointerShape::ResizeLeftRight),
            (IDC_SIZENWSE, PointerShape::ResizeDiagonal),
            (IDC_SIZENESW, PointerShape::ResizeOtherDiagonal),
            (IDC_SIZEALL, PointerShape::Move),
            (IDC_NO, PointerShape::NotAllowed),
            (IDC_HELP, PointerShape::Help),
        ];
        // SAFETY: loads shared system pointers, which are never freed.
        ids.into_iter()
            .filter_map(|(id, shape)| Some((unsafe { LoadCursorW(None, id) }.ok()?.0 as isize, shape)))
            .collect()
    });
    shapes.iter().find(|(h, _)| *h == cursor.0 as isize).map(|(_, s)| *s)
}

/// A small picture of every monitor, in the order [`DesktopCapture`]
/// numbers them, each fitting in `most`. Through GDI, which shrinks them
/// on the way and leaves Desktop Duplication (one per monitor and
/// program) to the stream. Locked or on a UAC prompt they come out black.
pub(crate) fn thumbnails(most: (u32, u32)) -> Result<Vec<Frame>> {
    // SAFETY: GDI calls on a screen DC we release and DIBs we own.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        super::session::follow_input_desktop();
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| os_error("looking at the monitors", e))?;
        let rects: Vec<RECT> = outputs(&factory).into_iter().map(|(_, _, r)| r).collect();
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err(os_error("looking at the monitors", "no screen to copy from"));
        }
        let mut out = Vec::with_capacity(rects.len());
        for r in rects {
            let (sw, sh) = ((r.right - r.left).max(1), (r.bottom - r.top).max(1));
            let (w, h) = fit(sw as u32, sh as u32, most.0, most.1);
            let mut frame = Frame::new(w, h);
            if let Ok(mut canvas) = Canvas::new(w, h) {
                SetStretchBltMode(canvas.dc, HALFTONE);
                let _ = SetBrushOrgEx(canvas.dc, 0, 0, None);
                let _ = StretchBlt(canvas.dc, 0, 0, w as i32, h as i32, Some(screen), r.left, r.top, sw, sh, SRCCOPY);
                let _ = GdiFlush();
                frame.bgra.copy_from_slice(canvas.pixels());
                for p in frame.bgra.as_chunks_mut::<4>().0 {
                    p[3] = 255;
                }
            }
            out.push(frame);
        }
        ReleaseDC(None, screen);
        Ok(out)
    }
}

impl DesktopCapture {
    /// Reads every monitor's size and place again (a factory made before
    /// a display mode changed may still give the old ones).
    fn replace_monitors(&mut self) {
        // SAFETY: plain queries.
        let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else { return };
        for (_, output, r) in outputs(&factory) {
            // SAFETY: a plain query.
            let Ok(name) = (unsafe { output.GetDesc() }).map(|d| d.DeviceName) else { continue };
            if let Some(i) = self.monitor_names.iter().position(|n| *n == name)
                && let Some(m) = self.monitors.get_mut(i)
            {
                *m = monitor_at(&r, m.primary);
            }
        }
    }
}

/// A monitor covering `r` of the desktop.
fn monitor_at(r: &RECT, primary: bool) -> Monitor {
    Monitor {
        width: u16::try_from(r.right - r.left).unwrap_or(u16::MAX),
        height: u16::try_from(r.bottom - r.top).unwrap_or(u16::MAX),
        primary,
        place: Some((r.left, r.top)),
    }
}

fn gdi_name(output: &IDXGIOutput1) -> GdiName {
    // SAFETY: a plain query.
    unsafe { output.GetDesc() }.map(|d| d.DeviceName).unwrap_or_default()
}

/// Every monitor showing part of the desktop: its adapter, its output and
/// where it is, left to right then top to bottom.
fn outputs(factory: &IDXGIFactory1) -> Vec<(IDXGIAdapter1, IDXGIOutput1, RECT)> {
    let mut all = Vec::new();
    // SAFETY: enumerations stop at the first error (no more items).
    unsafe {
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else { break };
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else { break };
                let Ok(desc) = output.GetDesc() else { continue };
                let Ok(output1) = output.cast::<IDXGIOutput1>() else { continue };
                if desc.AttachedToDesktop.as_bool() {
                    all.push((adapter.clone(), output1, desc.DesktopCoordinates));
                }
            }
        }
    }
    all.sort_by_key(|(_, _, r)| (r.left, r.top));
    all
}

/// Brings a monitor's HDR picture (scRGB in 16-bit floating point) back to
/// 8-bit sRGB: the brightness Windows gives ordinary windows becomes
/// white, so they look exactly as they would without HDR; anything
/// brighter (HDR video, games) is clipped to white.
struct Tonemap {
    /// The SDR content brightness it was made for, in nits.
    white: f32,
    /// The 8-bit sRGB value of each 16-bit float, by its bits.
    lut: Vec<u8>,
    /// When `white` was last looked up.
    checked: Instant,
}

impl Tonemap {
    fn new(white: f32) -> Self {
        // scRGB's 1.0 is 80 nits.
        let scale = 80.0 / white.max(1.0);
        let lut = (0..=u16::MAX).map(|h| srgb_byte(half_to_f32(h) * scale)).collect();
        Tonemap { white, lut, checked: Instant::now() }
    }

    /// Converts `src`, rows of `pitch` bytes holding `width` pixels of
    /// R, G, B, A in 16-bit floats, into BGRA rows in `dst`, split
    /// between threads.
    fn convert(&self, src: &[u8], pitch: usize, width: usize, dst: &mut [u8]) {
        let row = width * 4;
        if row == 0 {
            return;
        }
        let height = dst.len() / row;
        let per = height.div_ceil(threads()).max(16);
        let lut = &self.lut[..];
        std::thread::scope(|s| {
            for (i, band) in dst.chunks_mut(per * row).enumerate() {
                s.spawn(move || {
                    for (j, out) in band.chunks_exact_mut(row).enumerate() {
                        let line = &src[(i * per + j) * pitch..][..width * 8];
                        for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(line.as_chunks::<8>().0) {
                            let c = |k: usize| lut[usize::from(u16::from_le_bytes([p[k], p[k + 1]]))];
                            *o = [c(4), c(2), c(0), 255];
                        }
                    }
                });
            }
        });
    }
}

/// Linear light (1.0 is white) as an 8-bit sRGB value.
fn srgb_byte(x: f32) -> u8 {
    // Below black, NaN, and beyond what sRGB holds (other colors of a
    // wider gamut) are clipped.
    if x.is_nan() || x <= 0.0 {
        return 0;
    }
    if x >= 1.0 {
        return 255;
    }
    let v = if x <= 0.003_130_8 { 12.92 * x } else { 1.055 * x.powf(1.0 / 2.4) - 0.055 };
    (v * 255.0 + 0.5) as u8
}

/// A 16-bit (half precision) float, from its bits.
fn half_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = i32::from((h >> 10) & 0x1f);
    let mantissa = f32::from(h & 0x3ff);
    sign * match exp {
        0 => mantissa * 2f32.powi(-24),
        31 if mantissa == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        _ => (1.0 + mantissa / 1024.0) * 2f32.powi(exp - 15),
    }
}

fn rounded_hz(n: u32, d: u32) -> Option<u32> {
    let hz = (u64::from(n) + u64::from(d) / 2).checked_div(u64::from(d))? as u32;
    (hz > 1).then_some(hz)
}

pub(super) fn current_hz(gdi_name: &[u16; 32]) -> Option<u32> {
    if let Some(path) = display_path(gdi_name) {
        let rate = path.targetInfo.refreshRate;
        if let Some(hz) = rounded_hz(rate.Numerator, rate.Denominator) {
            return Some(hz);
        }
    }
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: GDI names come from Windows, NUL terminated; size set above.
    unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(gdi_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
        .then_some(mode.dmDisplayFrequency)
        .filter(|&hz| hz > 1)
    }
}

fn display_path(gdi_name: &[u16; 32]) -> Option<DISPLAYCONFIG_PATH_INFO> {
    let name = |n: &[u16]| n.iter().take_while(|&&c| c != 0).copied().collect::<Vec<u16>>();
    let wanted = name(gdi_name);
    // SAFETY: the arrays are as long as Windows says, and each request
    // packet carries its own size.
    unsafe {
        let (mut paths_len, mut modes_len) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths_len, &mut modes_len) != ERROR_SUCCESS {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); paths_len as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); modes_len as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths_len,
            paths.as_mut_ptr(),
            &mut modes_len,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        paths.truncate(paths_len as usize);
        for path in &paths {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0 || name(&source.viewGdiDeviceName) != wanted {
                continue;
            }
            return Some(*path);
        }
    }
    None
}

/// Brightness in nits of SDR content on an HDR monitor. 200 nits, near
/// the middle of the Settings slider, when it can't be found.
fn sdr_white_nits(gdi_name: &[u16; 32]) -> f32 {
    if let Some(path) = display_path(gdi_name) {
        // SAFETY: request carries its size and the target from the active path.
        unsafe {
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                SDRWhiteLevel: 0,
            };
            if DisplayConfigGetDeviceInfo(&mut white.header) == 0 && white.SDRWhiteLevel > 0 {
                // In thousandths of 80 nits.
                return white.SDRWhiteLevel as f32 / 1000.0 * 80.0;
            }
        }
    }
    200.0
}

/// A display mode: its size in pixels and how many times a second it
/// refreshes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mode {
    width: u32,
    height: u32,
    hz: u32,
}

/// How much smaller, in pixels, a mode may be than the one in use and
/// still be chosen (and as much bigger: 1 / this). A mode much smaller
/// than now crowds the desktop and makes everything on it bigger; much
/// bigger, everything smaller. Either way the scale set in Windows'
/// display settings no longer suits it.
const SMALLEST: f64 = 0.7;

/// How far apart two shapes (width over height) can be, as a fraction,
/// and still count as the same: 1366×768 is 16:9.
const SAME_SHAPE: f64 = 0.01;

/// The mode, of `modes`, that shows this monitor best on a watcher's
/// `screen`: the shape of `screen`, or the nearest to it, so the picture
/// fills it with no black bars; of those, the size nearest `now`, so the
/// desktop, and the scale Windows draws it at, stay much as they are.
/// Within [`SMALLEST`] of `now` only. The picture is then made bigger or
/// smaller to fill `screen`. `None` when no mode is nearer `screen`'s
/// shape than `now`, or the watcher couldn't tell its size.
fn best_mode(now: Mode, modes: &[Mode], screen: (u32, u32)) -> Option<Mode> {
    let (sw, sh) = screen;
    // A watcher that can't tell its size asks for the largest there is.
    let unknown = u32::from(u16::MAX);
    if sw == 0 || sh == 0 || sw >= unknown || sh >= unknown || now.width == 0 || now.height == 0 {
        return None;
    }
    let shape = |w: u32, h: u32| (f64::from(w) / f64::from(h)).ln();
    let area = |m: &Mode| f64::from(m.width) * f64::from(m.height);
    // How far each is from the shape wanted, and from the size now, as
    // logarithms: twice as wide is as far as half as wide.
    let off_shape = |m: &Mode| (shape(m.width, m.height) - shape(sw, sh)).abs();
    let off_size = |m: &Mode| (area(m) / area(&now)).ln().abs();
    let same = (1.0 + SAME_SHAPE).ln();
    let worth = off_shape(&now) - same;
    let candidates: Vec<&Mode> = modes
        .iter()
        .filter(|m| m.width > 0 && m.height > 0)
        .filter(|m| off_size(m) <= -SMALLEST.ln() + 1e-9 && off_shape(m) <= worth)
        .collect();
    let nearest = candidates.iter().map(|m| off_shape(m)).fold(f64::INFINITY, f64::min);
    // The same refresh rate as now where it can be had, else the fastest.
    candidates
        .into_iter()
        .filter(|m| off_shape(m) <= nearest + same)
        .min_by(|a, b| {
            off_size(a).total_cmp(&off_size(b)).then((b.hz == now.hz).cmp(&(a.hz == now.hz))).then(b.hz.cmp(&a.hz))
        })
        .copied()
}

/// Monitors whose display mode a [`ModeChange`] holds, by GDI name: one
/// watcher's choice at a time.
static CHANGED: Mutex<Vec<[u16; 32]>> = Mutex::new(Vec::new());

/// A monitor switched to the display mode that suits a watcher's screen,
/// for as long as this lives. The change is never saved: dropping this
/// puts the mode in Settings back, and so does Windows if Otherdesk ends
/// without dropping it, or the computer restarts.
struct ModeChange {
    gdi_name: [u16; 32],
}

impl ModeChange {
    /// Switches monitor `gdi_name` to the mode of its own that shows it
    /// best on `screen`, if it has a better one than now and no other
    /// watcher chose one.
    fn to_suit(gdi_name: &[u16; 32], screen: (u32, u32)) -> Option<Self> {
        let name = PCWSTR(gdi_name.as_ptr());
        let blank = || DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
        let mut changed = CHANGED.lock().unwrap_or_else(|e| e.into_inner());
        if changed.contains(gdi_name) {
            return None;
        }
        // SAFETY: each DEVMODEW carries its size; `name` ends in a NUL.
        unsafe {
            let mut current = blank();
            if !EnumDisplaySettingsExW(name, ENUM_CURRENT_SETTINGS, &mut current, ENUM_DISPLAY_SETTINGS_FLAGS(0))
                .as_bool()
            {
                return None;
            }
            // A monitor turned on its side lists its modes the other way
            // round: left as it is.
            if current.Anonymous1.Anonymous2.dmDisplayOrientation != DMDO_DEFAULT {
                return None;
            }
            let now = Mode { width: current.dmPelsWidth, height: current.dmPelsHeight, hz: current.dmDisplayFrequency };
            let mut modes = Vec::new();
            for i in 0.. {
                let mut m = blank();
                if !EnumDisplaySettingsExW(name, ENUM_DISPLAY_SETTINGS_MODE(i), &mut m, ENUM_DISPLAY_SETTINGS_FLAGS(0))
                    .as_bool()
                {
                    break;
                }
                if m.dmBitsPerPel == current.dmBitsPerPel
                    && m.Anonymous1.Anonymous2.dmDisplayOrientation == DMDO_DEFAULT
                {
                    modes.push(Mode { width: m.dmPelsWidth, height: m.dmPelsHeight, hz: m.dmDisplayFrequency });
                }
            }
            let best = best_mode(now, &modes, screen)?;
            let mut set = current;
            set.dmPelsWidth = best.width;
            set.dmPelsHeight = best.height;
            set.dmDisplayFrequency = best.hz;
            set.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
            // Full screen: for now only, not saved in Settings.
            if ChangeDisplaySettingsExW(name, Some(&set), None, CDS_FULLSCREEN, None) != DISP_CHANGE_SUCCESSFUL {
                return None;
            }
        }
        changed.push(*gdi_name);
        Some(ModeChange { gdi_name: *gdi_name })
    }
}

impl Drop for ModeChange {
    fn drop(&mut self) {
        // SAFETY: no mode with no flags puts back the one in Settings.
        unsafe {
            let _ = ChangeDisplaySettingsExW(PCWSTR(self.gdi_name.as_ptr()), None, None, CDS_TYPE(0), None);
        }
        CHANGED.lock().unwrap_or_else(|e| e.into_inner()).retain(|n| *n != self.gdi_name);
    }
}

fn icon_info(cursor: HCURSOR) -> (POINT, i32, i32) {
    let mut info = ICONINFO::default();
    let mut bitmap = BITMAP::default();
    // SAFETY: GetIconInfo makes two bitmaps we must delete.
    unsafe {
        if GetIconInfo(HICON(cursor.0), &mut info).is_err() {
            return (POINT::default(), 0, 0);
        }
        if !info.hbmMask.is_invalid() {
            GetObjectW(
                HGDIOBJ(info.hbmMask.0),
                size_of::<BITMAP>() as i32,
                Some(std::ptr::addr_of_mut!(bitmap).cast()),
            );
            let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        }
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
        } else {
            // Monochrome masks store AND and XOR one above the other.
            bitmap.bmHeight /= 2;
        }
    }
    (POINT { x: info.xHotspot as i32, y: info.yHotspot as i32 }, bitmap.bmWidth, bitmap.bmHeight)
}

/// A picture GDI can draw on, for putting the pointer on the screen.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    len: usize,
}

impl Canvas {
    fn new(width: u32, height: u32) -> windows::core::Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative: rows top to bottom, like a frame.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: a DIB section selected into a memory DC we own.
        unsafe {
            let dc = CreateCompatibleDC(None);
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) => bitmap,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(e);
                }
            };
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            Ok(Canvas { dc, bitmap, old, bits: bits.cast(), len: width as usize * height as usize * 4 })
        }
    }

    fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the DIB section holds `len` bytes for as long as it lives.
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.len) }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: undoes `new`.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

/// How many GDI objects this program holds.
#[cfg(test)]
pub(super) fn gdi_objects() -> u32 {
    use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};
    // SAFETY: a plain query about this process.
    unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_canvas_that_cannot_be_made_leaves_nothing_behind() {
        let before = gdi_objects();
        for _ in 0..500 {
            assert!(Canvas::new(0, 0).is_err());
        }
        // Other tests draw meanwhile.
        assert!(gdi_objects() < before + 250);
    }

    fn named(name: &str) -> GdiName {
        let mut out = [0; 32];
        name.encode_utf16().zip(&mut out).for_each(|(c, o)| *o = c);
        out
    }

    #[test]
    fn a_monitor_that_is_gone_gives_way_to_the_main_one() {
        let at = |left| RECT { left, top: 0, right: left + 1920, bottom: 1080 };
        let (left, main, right) = (named("left"), named("main"), named("right"));
        let now = [(left, at(-1920)), (main, at(0)), (right, at(1920))];
        let time = Instant::now() + GONE_AFTER;
        let after = |now, wanted, away| still_there(now, wanted, &mut Some(time - away), time).map_err(|e| why(&e));
        let moment = Duration::from_millis(500);
        assert_eq!(after(&now, &right, moment), Ok(2));
        // Away for a moment, it may come back.
        assert_eq!(after(&now[..2], &right, moment), Err(NO_PICTURE));
        assert_eq!(after(&now[..2], &right, GONE_AFTER), Ok(1));
        // The one to its left went: the same one, at its new number.
        assert_eq!(after(&now[1..], &right, moment), Ok(1));
        // While Windows moves the others, none may be at the corner yet.
        assert_eq!(after(&now[2..], &main, GONE_AFTER), Ok(0));
        assert_eq!(after(&[], &main, GONE_AFTER), Err(NO_MONITOR));
    }

    #[test]
    fn a_monitor_back_after_the_main_one_is_waited_for() {
        let at = |left| RECT { left, top: 0, right: left + 1920, bottom: 1080 };
        let (main, right) = (named("main"), named("right"));
        let both = [(main, at(0)), (right, at(1920))];
        let start = Instant::now();
        let mut since = None;
        let mut look = |now: &[_], ms| {
            still_there(now, &right, &mut since, start + Duration::from_millis(ms)).map_err(|e| why(&e))
        };
        // All off for a while, then back one by one.
        assert_eq!(look(&both[..1], 0), Err(NO_PICTURE));
        assert_eq!(look(&[], 500), Err(NO_MONITOR));
        assert_eq!(look(&[], 60_000), Err(NO_MONITOR));
        assert_eq!(look(&both[..1], 60_500), Err(NO_PICTURE), "the main one came back first");
        assert_eq!(look(&both, 61_000), Ok(1));
        // Only the main one comes back.
        assert_eq!(look(&[], 70_000), Err(NO_MONITOR));
        assert_eq!(look(&both[..1], 80_000), Err(NO_PICTURE));
        assert_eq!(look(&both[..1], 82_000), Ok(0));
    }

    #[test]
    fn only_a_locked_screen_is_called_locked() {
        assert_eq!(why(&E_ACCESSDENIED.into()), LOCKED);
        assert_eq!(why(&DXGI_ERROR_NOT_FOUND.into()), NO_MONITOR);
        assert_eq!(why(&DXGI_ERROR_ACCESS_LOST.into()), NO_PICTURE);
    }

    /// Only off-screen, solid-color textures and Windows' shared icons. Never
    /// reads or moves the actual pointer, opens a window or duplicates a screen.
    #[test]
    #[ignore = "requires a D3D11 video device"]
    fn stream_cursor_matches_gdi_and_restores_the_desktop() -> windows::core::Result<()> {
        let device = video_device().unwrap();
        let mut overlay = cursor::Overlay::new(&device)?;
        let (w, h) = (128, 96);
        let background = Frame::filled(w, h, [32, 143, 215, 255]);
        let mut expected = Canvas::new(w, h)?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        // SAFETY: upload the full synthetic picture; GDI draws into our DIB.
        unsafe {
            let mut desktop = None;
            device.CreateTexture2D(&desc, None, Some(&mut desktop))?;
            let desktop = desktop.unwrap();
            device.GetImmediateContext()?.UpdateSubresource(
                &desktop,
                0,
                None,
                background.bgra.as_ptr().cast(),
                w * 4,
                0,
            );
            let image = GpuFrame::new(desktop.clone(), 0, w, h);
            for id in [IDC_ARROW, IDC_IBEAM] {
                let cursor = LoadCursorW(None, id)?;
                let (hotspot, _, _) = icon_info(cursor);
                for (x, y) in [(32, 32), (-6, -4), (120, 88), (256, 0)] {
                    expected.pixels().copy_from_slice(&background.bgra);
                    DrawIconEx(expected.dc, x, y, HICON(cursor.0), 0, 0, 0, None, DI_NORMAL)?;
                    GdiFlush().ok()?;
                    let at = POINT { x: x + hotspot.x, y: y + hotspot.y };
                    overlay.draw(&desktop, cursor, at, || {
                        let got = image.to_cpu().unwrap();
                        let max = got
                            .bgra
                            .iter()
                            .zip(expected.pixels())
                            .enumerate()
                            .filter(|(i, _)| i % 4 != 3)
                            .map(|(_, (a, b))| a.abs_diff(*b))
                            .max()
                            .unwrap();
                        assert!(max <= 2, "cursor at {x},{y}: max channel difference {max}");
                        Ok(())
                    })?;
                    assert_eq!(image.to_cpu().unwrap(), background);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn stream_timing_ignores_pointer_ticks_and_restarts_after_clock_reset() {
        assert_eq!(rounded_hz(60_000, 1_001), Some(60));
        assert_eq!(rounded_hz(144, 1), Some(144));
        assert_eq!(rounded_hz(0, 0), None);
        assert_eq!(rounded_hz(1, 1), None);
        let mut frequency = 0;
        // SAFETY: a valid out-pointer; timestamps below are synthetic.
        unsafe { QueryPerformanceFrequency(&mut frequency).unwrap() };
        let mut last = None;
        assert_eq!(picture_interval(&mut last, frequency), None);
        assert_eq!(picture_interval(&mut last, 0), None);
        assert_eq!(picture_interval(&mut last, frequency * 2), Some(Duration::from_secs(1)));
        assert_eq!(picture_interval(&mut last, frequency * 2), None);
        assert_eq!(picture_interval(&mut last, 1), None);
        assert_eq!(picture_interval(&mut last, frequency + 1), Some(Duration::from_secs(1)));
    }

    #[test]
    fn stream_rotates_the_desktop_before_composing_the_pointer() {
        let src: Vec<_> = (1..=6).flat_map(|v| [v; 4]).collect();
        let mut dst = vec![0; src.len()];
        for (rotation, size, values) in [
            (DXGI_MODE_ROTATION_ROTATE90, (2, 3), [4, 1, 5, 2, 6, 3]),
            (DXGI_MODE_ROTATION_ROTATE180, (3, 2), [6, 5, 4, 3, 2, 1]),
            (DXGI_MODE_ROTATION_ROTATE270, (2, 3), [3, 6, 2, 5, 1, 4]),
        ] {
            assert_eq!(oriented((3, 2), rotation), size);
            rotate(&src, &mut dst, 3, 2, rotation);
            assert_eq!(dst.as_chunks::<4>().0, values.map(|v| [v; 4]));
        }
    }

    #[test]
    fn the_main_screen_can_be_captured() {
        let mut capture = DesktopCapture::new(None).unwrap();
        capture.next(Duration::from_millis(200)).unwrap();
        if capture.unavailable().is_some() {
            eprintln!("the screen is locked: nothing to capture");
            return;
        }
        // The first picture comes right away.
        let start = Instant::now();
        while !capture.next(Duration::from_millis(200)).unwrap() {
            assert!(start.elapsed() < Duration::from_secs(5), "no picture of the screen");
        }
        let frame = capture.frame().unwrap();
        assert!(frame.width >= 640 && frame.height >= 480, "{frame:?}");
        assert!(frame.bgra.iter().any(|&b| b != 0), "the screen came out all black");
        // Here rather than in a test of its own: one duplication per monitor
        // and program, which is why a new stream waits for the one before.
        // The monitor is gone, and what was known of it.
        let (name, showing, monitors) = (capture.gdi_name, capture.showing, capture.monitors());
        capture.gdi_name = named("gone");
        capture.showing = 7;
        capture.monitors.clear();
        capture.dup = None;
        assert_eq!(capture.unavailable(), None, "not known yet");
        capture.next(Duration::from_millis(200)).unwrap();
        assert_eq!(capture.unavailable(), Some(NO_PICTURE), "it may come back");
        capture.away_since = Instant::now().checked_sub(GONE_AFTER);
        capture.retry_at = None;
        capture.next(Duration::from_millis(200)).unwrap();
        if capture.unavailable().is_none() {
            assert_eq!((capture.gdi_name, capture.showing, capture.monitors()), (name, showing, monitors));
        }
    }

    #[test]
    fn every_monitor_has_a_thumbnail() {
        // Not through a `DesktopCapture`: one duplication per monitor and
        // program, and other tests run alongside.
        // SAFETY: a plain factory.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.unwrap();
        let monitors: Vec<RECT> = outputs(&factory).into_iter().map(|(_, _, r)| r).collect();
        let thumbs = thumbnails((320, 200)).unwrap();
        assert_eq!(thumbs.len(), monitors.len());
        for (t, r) in thumbs.iter().zip(&monitors) {
            assert!(t.width <= 320 && t.height <= 200 && t.width > 0, "{t:?}");
            // The monitor's shape, within a pixel.
            let (w, h) = ((r.right - r.left) as u64, (r.bottom - r.top) as u64);
            let want = w * u64::from(t.height);
            assert!(want.abs_diff(h * u64::from(t.width)) <= w.max(h), "{t:?}");
        }
    }

    fn mode(width: u32, height: u32, hz: u32) -> Mode {
        Mode { width, height, hz }
    }

    #[test]
    fn the_mode_chosen_has_the_watchers_shape_and_about_the_size_now() {
        // A 1080p monitor and what its GPU offers.
        let monitor = [
            mode(1920, 1080, 60),
            mode(1680, 1050, 60),
            mode(1600, 900, 60),
            mode(1440, 900, 60),
            mode(1280, 1024, 60),
            mode(1280, 800, 60),
            mode(1280, 720, 60),
        ];
        let now = mode(1920, 1080, 60);
        // A 16:10 watcher, whatever its size: the 16:10 mode nearest
        // 1920×1080, not the one nearest the watcher's size.
        assert_eq!(best_mode(now, &monitor, (1920, 1200)), Some(mode(1680, 1050, 60)));
        assert_eq!(best_mode(now, &monitor, (2560, 1600)), Some(mode(1680, 1050, 60)));
        assert_eq!(best_mode(now, &monitor, (1280, 800)), Some(mode(1680, 1050, 60)));
        // A 16:9 watcher, or one as good as (1366×768): already its shape.
        assert_eq!(best_mode(now, &monitor, (2560, 1440)), None);
        assert_eq!(best_mode(now, &monitor, (1366, 768)), None);
        // A 4:3 watcher, which no mode near this size has: the nearest
        // shape that does (1280×1024 is 5:4, but too small).
        assert_eq!(best_mode(now, &monitor, (1600, 1200)), Some(mode(1680, 1050, 60)));
        // With GPU scaling, a 16:10 mode a little bigger than now is nearer
        // its size than one a little smaller.
        let scaled = [mode(1920, 1080, 60), mode(1920, 1200, 60), mode(1680, 1050, 60)];
        assert_eq!(best_mode(now, &scaled, (2560, 1600)), Some(mode(1920, 1200, 60)));

        // A 16:10 laptop panel.
        let laptop = [
            mode(2880, 1800, 120),
            mode(2880, 1800, 60),
            mode(2560, 1600, 60),
            mode(2560, 1440, 60),
            mode(1920, 1200, 60),
            mode(1920, 1080, 120),
            mode(1280, 720, 60),
        ];
        let now = mode(2880, 1800, 120);
        // A 1080p watcher: the 16:9 mode nearest 2880×1800, not 1920×1080.
        assert_eq!(best_mode(now, &laptop, (1920, 1080)), Some(mode(2560, 1440, 60)));
        // A 16:10 watcher, even a smaller one: nothing to change.
        assert_eq!(best_mode(now, &laptop, (1920, 1200)), None);
        // No 16:9 mode within 30% of the pixels: left as it is.
        let few: Vec<Mode> = laptop.into_iter().filter(|m| m.width != 2560 || m.height != 1440).collect();
        assert_eq!(best_mode(now, &few, (1920, 1080)), None);

        // A 4K monitor watched on 16:10: its 16:10 modes are far smaller.
        let uhd = [mode(3840, 2160, 60), mode(3200, 1800, 60), mode(2560, 1600, 60)];
        assert_eq!(best_mode(mode(3840, 2160, 60), &uhd, (1920, 1200)), None);

        // A watcher that couldn't tell its size, or none listed.
        assert_eq!(best_mode(mode(1920, 1080, 60), &monitor, (u32::from(u16::MAX), u32::from(u16::MAX))), None);
        assert_eq!(best_mode(mode(1920, 1080, 60), &monitor, (0, 0)), None);
        assert_eq!(best_mode(mode(1920, 1080, 60), &[], (1920, 1200)), None);
    }

    #[test]
    fn the_mode_chosen_keeps_the_refresh_rate_or_takes_the_fastest() {
        let modes = [mode(1920, 1080, 144), mode(1680, 1050, 60), mode(1680, 1050, 144), mode(1680, 1050, 100)];
        assert_eq!(best_mode(mode(1920, 1080, 144), &modes, (1920, 1200)), Some(mode(1680, 1050, 144)));
        assert_eq!(best_mode(mode(1920, 1080, 75), &modes, (1920, 1200)), Some(mode(1680, 1050, 144)));
        let slower = [mode(1680, 1050, 60), mode(1680, 1050, 100)];
        assert_eq!(best_mode(mode(1920, 1080, 75), &slower, (1920, 1200)), Some(mode(1680, 1050, 100)));
    }

    #[test]
    fn half_floats_are_read() {
        assert_eq!(half_to_f32(0x0000), 0.0);
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0xc000), -2.0);
        assert_eq!(half_to_f32(0x3800), 0.5);
        assert_eq!(half_to_f32(0x7bff), 65504.0);
        assert_eq!(half_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(half_to_f32(0x7c00), f32::INFINITY);
        assert!(half_to_f32(0x7e00).is_nan());
    }

    /// The bits of the 16-bit float nearest `x` (normal numbers only).
    fn half_of(x: f32) -> u16 {
        (0..=u16::MAX)
            .filter(|&h| half_to_f32(h).is_finite())
            .min_by(|&a, &b| (half_to_f32(a) - x).abs().total_cmp(&(half_to_f32(b) - x).abs()))
            .unwrap()
    }

    #[test]
    fn hdr_pictures_come_back_as_they_would_look_without_hdr() {
        // Windows puts an ordinary window's sRGB colors on an HDR desktop
        // as linear light, its white at the SDR content brightness.
        let white = 240.0;
        let tonemap = Tonemap::new(white);
        let to_scrgb = |c: u8| {
            let v = f32::from(c) / 255.0;
            let linear = if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
            half_of(linear * white / 80.0)
        };
        for c in [0u8, 1, 10, 64, 128, 200, 254, 255] {
            let back = tonemap.lut[usize::from(to_scrgb(c))];
            assert!(back.abs_diff(c) <= 1, "{c} came back as {back}");
        }
        // Brighter than white (HDR video), below black, or outside sRGB.
        assert_eq!(tonemap.lut[usize::from(half_of(10.0))], 255);
        assert_eq!(tonemap.lut[usize::from(half_of(-0.25))], 0);
        assert_eq!(tonemap.lut[0x7e00], 0);

        // Two pixels: R, G, B, A each a little-endian half, then padding
        // to the row pitch; they come out B, G, R, A.
        let mut src = Vec::new();
        for c in [[255u8, 128, 0], [10, 200, 64]] {
            for v in c {
                src.extend(to_scrgb(v).to_le_bytes());
            }
            src.extend(half_of(1.0).to_le_bytes());
        }
        src.resize(32, 0);
        let mut dst = vec![0; 8];
        tonemap.convert(&src, 32, 2, &mut dst);
        let near = |a: &[u8], b: &[u8]| a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1);
        assert!(near(&dst, &[0, 128, 255, 255, 64, 200, 10, 255]), "{dst:?}");
    }

    /// Captures the main screen and says whether it is in HDR, and at
    /// what SDR content brightness. Ignored by default: `cargo test -p
    /// otherdesk-platform -- --ignored --nocapture hdr_capture`.
    #[test]
    #[ignore]
    fn hdr_capture_looks_right() {
        let mut capture = DesktopCapture::new(None).unwrap();
        let start = Instant::now();
        while !capture.next(Duration::from_millis(200)).unwrap() {
            if let Some(why) = capture.unavailable() {
                eprintln!("{why}: nothing to capture");
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "no picture of the screen");
        }
        let hdr = capture.format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let white = capture.tonemap.as_ref().map(|t| t.white);
        let frame = capture.frame().unwrap();
        eprintln!("{}x{}, HDR: {hdr}, SDR white: {white:?} nits", frame.width, frame.height);
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, frame.width, frame.height);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().unwrap();
            let rgba: Vec<u8> = frame.bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]).collect();
            writer.write_image_data(&rgba).unwrap();
        }
        let path = std::env::temp_dir().join("otherdesk-capture.png");
        std::fs::write(&path, png).unwrap();
        eprintln!("saved to {}", path.display());
    }

    #[test]
    fn a_pointer_windows_draws_is_noticed_by_its_silence() {
        let mut drawn = DrawnIn::default();
        // Moves, each with a picture, that Windows tells of.
        for x in 0..10 {
            drawn.pictures += 1;
            drawn.told(true);
            assert!(!drawn.look(Some((x, 0))));
        }
        // One it is late to tell of, and pictures with the pointer still.
        for _ in 0..10 {
            drawn.pictures += 1;
            assert!(!drawn.look(Some((10, 0))));
        }
        // Moves on another monitor say nothing of this one.
        for _ in 0..10 {
            drawn.pictures += 1;
            assert!(!drawn.look(None));
        }
        drawn.told(false);
        let seen: Vec<bool> = (0..7)
            .map(|x| {
                drawn.pictures += 1;
                drawn.look(Some((x, 0)))
            })
            .collect();
        assert_eq!(seen, [false, false, false, false, false, true, true]);
        // Still or away, then shown apart again.
        assert!(drawn.look(Some((6, 0))) && !drawn.look(None) && drawn.look(Some((6, 0))));
        drawn.told(true);
        assert!(!drawn.look(Some((7, 0))));
    }

    /// With pointer trails on Windows draws the pointer itself: the watcher
    /// must not be given another. Moves the pointer, and puts both back.
    /// Ignored by default: `cargo test -p otherdesk-platform -- --ignored
    /// windows_draws`.
    #[test]
    #[ignore]
    fn a_pointer_windows_draws_is_not_drawn_again() {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, SPI_GETMOUSETRAILS, SPI_SETMOUSETRAILS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetCursorPos,
            SystemParametersInfoW,
        };
        let once = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
        let (mut was, mut trails) = (POINT::default(), 0i32);
        let mut seen = Vec::new();
        // SAFETY: valid out-pointers; the setting isn't saved, and is put back.
        unsafe {
            GetCursorPos(&mut was).unwrap();
            SystemParametersInfoW(SPI_GETMOUSETRAILS, 0, Some((&raw mut trails).cast()), once).unwrap();
            for on in [5, 0] {
                let _ = SystemParametersInfoW(SPI_SETMOUSETRAILS, on, None, once);
                let mut capture = DesktopCapture::new(None).unwrap();
                for i in 0..30 {
                    let _ = SetCursorPos(400 + i * 10, 400);
                    let _ = capture.next(Duration::from_millis(16));
                }
                let shown = capture.pointer.is_some() || capture.stand_in.is_some();
                seen.push((capture.drawn_in.yes, capture.drawn_in.yes && shown));
            }
            let _ = SystemParametersInfoW(SPI_SETMOUSETRAILS, trails as u32, None, once);
            let _ = SetCursorPos(was.x, was.y);
        }
        assert_eq!(seen, [(true, false), (false, false)]);
    }

    /// Puts the pointer somewhere as a watcher would, then puts it back.
    /// Ignored by default: `cargo test -p otherdesk-platform -- --ignored
    /// our_pointer`.
    #[test]
    #[ignore]
    fn our_pointer_is_left_out_and_stood_in_for() {
        use crate::input::{InputEvent, InputInjector};
        use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};
        let mut capture = DesktopCapture::new(None).unwrap();
        let mut was = POINT::default();
        // SAFETY: valid out-pointer.
        unsafe { GetCursorPos(&mut was).unwrap() };
        let at = (20000, 20000);
        let mut injector = super::super::input::SendInputInjector::default();
        injector.inject(&InputEvent::MouseTo { x: at.0, y: at.1 }).unwrap();
        let trail = PointerTrail::default();
        capture.pointer_put_at(&trail);
        // After it was handed over, as when a watcher moves it meanwhile.
        trail.lock().unwrap().push_back(at);
        let start = Instant::now();
        let mut shape = None;
        while shape.is_none() && start.elapsed() < Duration::from_secs(2) {
            capture.next(Duration::from_millis(50)).unwrap();
            shape = capture.stand_in_pointer();
        }
        // Somewhere else: in the picture again.
        *trail.lock().unwrap() = [(40000, 40000)].into();
        capture.next(Duration::from_millis(50)).unwrap();
        let after = capture.stand_in_pointer();
        // SAFETY: putting the pointer back.
        unsafe {
            let _ = SetCursorPos(was.x, was.y);
        }
        assert!(shape.is_some(), "the pointer wasn't left out where we put it");
        assert_eq!(after, None);
    }
}
