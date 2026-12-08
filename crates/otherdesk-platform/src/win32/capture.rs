//! Capturing the main screen with Desktop Duplication, the API Windows
//! offers for screen sharing: the GPU hands over each new picture of the
//! desktop. The mouse pointer isn't in it, so it is drawn on afterwards.

#![allow(unsafe_code)]

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE, POINT, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1,
    IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GdiFlush, GetDC, HALFTONE, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject, SetBrushOrgEx,
    SetStretchBltMode, StretchBlt,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR, HICON, ICONINFO,
    IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW,
    IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, LoadCursorW,
};
use windows::core::Interface;
use windows::core::PCWSTR;

use crate::Result;
use crate::clipboard::os_error;
use crate::screen::{Capture, Frame, Monitor, PointerShape, ScreenArea, fit};

pub(crate) struct DesktopCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    /// Where the screen starts on the desktop, for placing the pointer.
    origin: POINT,
    dup: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    /// The desktop as last captured, without the pointer.
    clean: Vec<u8>,
    canvas: Option<Canvas>,
    frame: Option<Frame>,
    /// The pointer drawn on the last frame, to notice it moved.
    pointer: Option<(HCURSOR, POINT)>,
    /// Where the watcher put the pointer lately, 0 to 65535 both ways.
    put_at: Vec<(u16, u16)>,
    /// The pointer the watcher shows, while it is left out of the picture.
    stand_in: Option<PointerShape>,
    /// The real pointer shows where the watcher put it.
    follows: bool,
    hotspot: Option<(HCURSOR, POINT)>,
    retry_at: Option<Instant>,
    /// Every monitor, and which of them this captures.
    monitors: Vec<Monitor>,
    showing: usize,
    area: ScreenArea,
    /// The size the watcher asked the monitor to show, and the change
    /// that shows it (put back when dropped).
    asked_size: Option<(u32, u32)>,
    mode: Option<super::display_mode::ModeChange>,
}

// SAFETY: the COM objects and GDI handles are only used through `&mut self`
// by one thread at a time; D3D11 devices are free-threaded.
unsafe impl Send for DesktopCapture {}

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
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(fail)?;
            let mut all = outputs(&factory);
            let main = all.iter().position(|(_, _, r)| (r.left, r.top) == (0, 0)).unwrap_or(0);
            let showing = monitor.filter(|&i| i < all.len()).unwrap_or(main);
            let monitors = all
                .iter()
                .enumerate()
                .map(|(i, (_, _, r))| Monitor {
                    width: u16::try_from(r.right - r.left).unwrap_or(u16::MAX),
                    height: u16::try_from(r.bottom - r.top).unwrap_or(u16::MAX),
                    primary: i == main,
                })
                .collect();
            if all.is_empty() {
                return Err(fail("no screen found"));
            }
            let (adapter, output, r) = all.swap_remove(showing);
            let origin = POINT { x: r.left, y: r.top };
            let area = ScreenArea {
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(1) as u32,
                height: (r.bottom - r.top).max(1) as u32,
            };
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(fail)?;
            let mut capture = DesktopCapture {
                device: device.ok_or_else(|| fail("no Direct3D device"))?,
                context: context.ok_or_else(|| fail("no Direct3D device"))?,
                output,
                origin,
                dup: None,
                staging: None,
                clean: Vec::new(),
                canvas: None,
                frame: None,
                pointer: None,
                put_at: Vec::new(),
                stand_in: None,
                follows: true,
                hotspot: None,
                retry_at: None,
                monitors,
                showing,
                area,
                asked_size: None,
                mode: None,
            };
            // Locked or on a UAC prompt: `next` keeps trying.
            if let Err(e) = capture.duplicate() {
                if e.code() != E_ACCESSDENIED {
                    return Err(fail(e));
                }
                capture.retry_at = Some(Instant::now());
            }
            Ok(capture)
        }
    }

    fn duplicate(&mut self) -> windows::core::Result<()> {
        // SAFETY: as in `new`.
        unsafe {
            let dup = self.output.DuplicateOutput(&self.device)?;
            let mode = dup.GetDesc().ModeDesc;
            let (width, height) = (mode.Width, mode.Height);
            if self.frame.as_ref().is_none_or(|f| (f.width, f.height) != (width, height)) {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut staging))?;
                self.staging = staging;
                self.clean = vec![0; width as usize * height as usize * 4];
                self.canvas = Some(Canvas::new(width, height)?);
                self.frame = Some(Frame::new(width, height));
                self.pointer = None;
            }
            let desc = self.output.GetDesc()?;
            let r = desc.DesktopCoordinates;
            self.origin = POINT { x: r.left, y: r.top };
            // The monitor may show another size than before (asked to
            // match the watcher's screen, say).
            let (w, h) = ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32);
            self.area = ScreenArea { x: r.left, y: r.top, width: w, height: h };
            if let Some(m) = self.monitors.get_mut(self.showing) {
                m.width = u16::try_from(w).unwrap_or(u16::MAX);
                m.height = u16::try_from(h).unwrap_or(u16::MAX);
            }
            self.dup = Some(dup);
            Ok(())
        }
    }

    /// Copies the new desktop picture, if there is one, into `clean`.
    fn acquire(&mut self, timeout: Duration) -> windows::core::Result<bool> {
        let Some(dup) = &self.dup else { return Ok(false) };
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
            let copied = (|| -> windows::core::Result<()> {
                if present {
                    let texture: ID3D11Texture2D = resource.as_ref().expect("acquired a frame").cast()?;
                    let staging = self.staging.as_ref().expect("made with the duplication");
                    self.context.CopyResource(staging, &texture);
                }
                Ok(())
            })();
            dup.ReleaseFrame()?;
            copied?;
            if present {
                self.read_staging()?;
            }
            Ok(present)
        }
    }

    fn read_staging(&mut self) -> windows::core::Result<()> {
        let staging = self.staging.as_ref().expect("made with the duplication");
        let frame = self.frame.as_ref().expect("made with the duplication");
        let row = frame.width as usize * 4;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the mapped texture is `height` rows of `RowPitch` bytes.
        unsafe {
            self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let src =
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), mapped.RowPitch as usize * frame.height as usize);
            for (y, dst) in self.clean.chunks_exact_mut(row).enumerate() {
                let start = y * mapped.RowPitch as usize;
                dst.copy_from_slice(&src[start..start + row]);
            }
            self.context.Unmap(staging, 0);
        }
        Ok(())
    }

    /// Whether the pointer at `at` (on the desktop) is where the watcher
    /// put it lately.
    fn put_there(&self, at: POINT) -> bool {
        let Some(frame) = &self.frame else { return false };
        let (x, y) = (i64::from(at.x - self.origin.x), i64::from(at.y - self.origin.y));
        self.put_at.iter().any(|&(px, py)| {
            // How SendInput spreads 0 to 65535 over the screen's pixels.
            let px = i64::from(px) * i64::from(frame.width) / 65536;
            let py = i64::from(py) * i64::from(frame.height) / 65536;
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

    fn compose(&mut self, pointer: Option<(HCURSOR, POINT)>) {
        let frame = self.frame.as_mut().expect("made with the duplication");
        let canvas = self.canvas.as_mut().expect("made with the duplication");
        let Some((cursor, at)) = pointer else {
            frame.bgra.copy_from_slice(&self.clean);
            return;
        };
        canvas.pixels().copy_from_slice(&self.clean);
        let hotspot = match self.hotspot {
            Some((c, h)) if c == cursor => h,
            _ => {
                let h = hotspot_of(cursor);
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
        }
        frame.bgra.copy_from_slice(canvas.pixels());
    }
}

impl Capture for DesktopCapture {
    fn next(&mut self, timeout: Duration) -> Result<bool> {
        if self.dup.is_none() {
            // Lost to the lock screen, UAC or a display change: try again
            // now and then until it comes back.
            if self.retry_at.is_some_and(|t| Instant::now() < t) {
                std::thread::sleep(timeout.min(Duration::from_millis(100)));
                return Ok(false);
            }
            if self.duplicate().is_err() {
                self.retry_at = Some(Instant::now() + Duration::from_millis(500));
                return Ok(false);
            }
        }
        let desktop_changed = match self.acquire(timeout) {
            Ok(changed) => changed,
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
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
        self.stand_in = pointer.and_then(|(cursor, at)| self.put_there(at).then(|| shape_of(cursor)).flatten());
        let pointer = if self.stand_in.is_some() { None } else { pointer };
        if !desktop_changed && pointer == self.pointer {
            return Ok(false);
        }
        self.pointer = pointer;
        self.compose(pointer);
        Ok(true)
    }

    fn pointer_put_at(&mut self, recent: &[(u16, u16)]) {
        recent.clone_into(&mut self.put_at);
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

    fn match_size(&mut self, most: Option<(u32, u32)>) {
        if most == self.asked_size {
            return;
        }
        self.asked_size = most;
        // Back to its own size first, then to the new one.
        self.mode = None;
        // SAFETY: a plain query of the output we capture.
        if let (Some(most), Ok(desc)) = (most, unsafe { self.output.GetDesc() }) {
            self.mode = super::display_mode::change(&desc.DeviceName, most);
        }
    }

    fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }

    fn unavailable(&self) -> Option<&str> {
        // Windows keeps the lock screen and UAC prompts from being captured.
        self.dup.is_none().then_some("the screen is locked")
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

fn hotspot_of(cursor: HCURSOR) -> POINT {
    let mut info = ICONINFO::default();
    // SAFETY: GetIconInfo makes two bitmaps we must delete.
    unsafe {
        if GetIconInfo(HICON(cursor.0), &mut info).is_err() {
            return POINT::default();
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        }
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
        }
    }
    POINT { x: info.xHotspot as i32, y: info.yHotspot as i32 }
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
            let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
        capture.pointer_put_at(&[at]);
        let start = Instant::now();
        let mut shape = None;
        while shape.is_none() && start.elapsed() < Duration::from_secs(2) {
            capture.next(Duration::from_millis(50)).unwrap();
            shape = capture.stand_in_pointer();
        }
        // Somewhere else: in the picture again.
        capture.pointer_put_at(&[(40000, 40000)]);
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
