//! D3D11 resources shared by capture, Media Foundation and presentation.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{E_FAIL, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFTransform, IMFVideoSampleAllocatorCallback,
    IMFVideoSampleAllocatorEx, MF_E_SAMPLEALLOCATOR_EMPTY, MF_SA_D3D11_AWARE, MFCreateDXGIDeviceManager,
    MFCreateVideoSampleAllocatorEx, MFT_MESSAGE_SET_D3D_MANAGER,
};
use windows::core::{Interface, Result};

use super::{Frame, Nv12, Runtime, Stamp, fail, invalid_pair, nv12_to_bgra};

static DEVICE: Mutex<Option<ID3D11Device>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(super) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub(crate) fn video_device() -> crate::Result<ID3D11Device> {
    device().map_err(fail("creating the D3D11 video device"))
}

fn device() -> Result<ID3D11Device> {
    let mut cached = DEVICE.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: only publish a hardware device after enabling synchronization
    // of its immediate context, which is also used by MF's own threads.
    unsafe {
        if let Some(d) = cached.as_ref() {
            if d.GetDeviceRemovedReason().is_ok() {
                return Ok(d.clone());
            }
            *cached = None;
            GENERATION.fetch_add(1, Ordering::Release);
        }
        let mut d = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut d),
            None,
            None,
        )?;
        let d = d.ok_or(E_FAIL)?;
        let lock: ID3D11Multithread = d.GetImmediateContext()?.cast()?;
        let _ = lock.SetMultithreadProtected(true);
        if !lock.GetMultithreadProtected().as_bool() {
            return Err(E_FAIL.into());
        }
        *cached = Some(d.clone());
        Ok(d)
    }
}

impl GpuFrame {
    /// One staging surface per consumer thread, never shared while mapped.
    pub(super) fn read<R>(&self, each: impl FnOnce(Nv12) -> R) -> Result<R> {
        thread_local! {
            static STAGING: RefCell<Option<(D3D11_TEXTURE2D_DESC, ID3D11Texture2D)>> = const { RefCell::new(None) };
        }
        let mut d = self.desc()?;
        if d.Format != DXGI_FORMAT_NV12 && d.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(invalid_pair());
        }
        d.ArraySize = 1;
        d.Usage = D3D11_USAGE_STAGING;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        d.BindFlags = 0;
        d.MiscFlags = 0;
        // SAFETY: staging has the source subresource's exact shape. D3D11
        // maps NV12 as Height luma and Height/2 chroma rows of RowPitch.
        unsafe {
            let device = self.texture.GetDevice()?;
            let context = device.GetImmediateContext()?;
            STAGING.with_borrow_mut(|slot| {
                if slot.as_ref().is_none_or(|(old, t)| *old != d || t.GetDevice().ok().as_ref() != Some(&device)) {
                    let mut dst = None;
                    device.CreateTexture2D(&d, None, Some(&mut dst))?;
                    *slot = Some((d, dst.ok_or(E_FAIL)?));
                }
                let dst = &slot.as_ref().unwrap().1;
                context.CopySubresourceRegion(dst, 0, 0, 0, 0, &self.texture, self.subresource, None);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                context.Map(dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let pitch = mapped.RowPitch as usize;
                let rows = d.Height as usize;
                let len = pitch * if d.Format == DXGI_FORMAT_NV12 { rows + rows / 2 } else { rows };
                let data = std::slice::from_raw_parts(mapped.pData.cast(), len);
                let result = each(Nv12 { time: None, data, pitch, chroma_row: rows });
                context.Unmap(dst, 0);
                Ok(result)
            })
        }
    }

    pub fn to_cpu(&self) -> crate::Result<Frame> {
        let format = self.desc().map_err(fail("checking the video texture"))?.Format;
        self.read(|p| {
            if format == DXGI_FORMAT_NV12 {
                return nv12_to_bgra(p.data, p.pitch, p.chroma_row, self.width, self.height);
            }
            let mut frame = Frame::new(self.width, self.height);
            for (dst, src) in frame.bgra.chunks_mut(self.width as usize * 4).zip(p.data.chunks(p.pitch)) {
                dst.copy_from_slice(&src[..dst.len()]);
            }
            frame
        })
        .map_err(fail("reading the video texture"))
    }

    /// A mark the graphics chip passes once it has decoded the picture: the
    /// decoder hands a picture over as soon as it has asked for it. (An
    /// event query doesn't wait for the video engine: a copy of a corner of
    /// the picture does.) Take it before the decoder has the next picture.
    pub fn mark(&self) -> Option<GpuMark> {
        let mut d = self.desc().ok()?;
        d.Width = d.Width.min(16) & !1;
        d.Height = d.Height.min(16) & !1;
        if d.Width == 0 || d.Height == 0 {
            return None;
        }
        d.MipLevels = 1;
        d.ArraySize = 1;
        d.Usage = D3D11_USAGE_STAGING;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        d.BindFlags = 0;
        d.MiscFlags = 0;
        let corner = D3D11_BOX { left: 0, top: 0, front: 0, right: d.Width, bottom: d.Height, back: 1 };
        // SAFETY: the copy is of the picture's own subresource, within its
        // size, to a staging texture of its format made for it, on its
        // device's immediate context, which is synchronized for any thread.
        unsafe {
            let device = self.texture.GetDevice().ok()?;
            let context = device.GetImmediateContext().ok()?;
            let mut made = None;
            device.CreateTexture2D(&d, None, Some(&mut made)).ok()?;
            let copy = made?;
            context.CopySubresourceRegion(&copy, 0, 0, 0, 0, &self.texture, self.subresource, Some(&corner));
            // Sent now: a map that doesn't wait doesn't send it either.
            context.Flush();
            Some(GpuMark { context, copy })
        }
    }

    /// The brightness of the first `rows` rows, unconverted: for a test
    /// that reads a mark along the top of the picture as a window would
    /// get it, without copying all of it to the CPU.
    #[doc(hidden)]
    pub fn top_luma(&self, rows: u32) -> crate::Result<Vec<u8>> {
        let format = self.desc().map_err(fail("checking the video texture"))?.Format;
        if format != DXGI_FORMAT_NV12 {
            return Err(crate::PlatformError::Unsupported);
        }
        self.read(|p| {
            let width = self.width as usize;
            p.data.chunks(p.pitch).take(rows as usize).flat_map(|row| row[..width].iter().copied()).collect()
        })
        .map_err(fail("reading the video texture"))
    }
}

/// See [`GpuFrame::mark`].
pub struct GpuMark {
    context: ID3D11DeviceContext,
    copy: ID3D11Texture2D,
}

impl GpuMark {
    /// Waits, until `until` at the latest, for the graphics chip to pass
    /// the mark. True once it has.
    pub fn wait(&self, until: std::time::Instant) -> bool {
        loop {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: the copy belongs to this synchronized context and is
            // unmapped at once; nothing reads what it maps.
            let asked = unsafe {
                self.context.Map(&self.copy, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped))
            };
            match asked {
                Ok(()) => {
                    // SAFETY: mapped just above.
                    unsafe { self.context.Unmap(&self.copy, 0) };
                    return true;
                }
                Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => {}
                Err(_) => return false,
            }
            if std::time::Instant::now() >= until {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_micros(250));
        }
    }
}

pub(super) struct Manager {
    pub device: ID3D11Device,
    pub dxgi: IMFDXGIDeviceManager,
}

impl Manager {
    pub fn attach(mft: &IMFTransform) -> Result<Self> {
        // SAFETY: the transform is unlocked but has no types yet. Keep the
        // manager and its device alive for the lifetime of this transform.
        unsafe {
            if mft.GetAttributes()?.GetUINT32(&MF_SA_D3D11_AWARE)? == 0 {
                return Err(E_FAIL.into());
            }
            let device = device()?;
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let dxgi = manager.ok_or(E_FAIL)?;
            dxgi.ResetDevice(&device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi.as_raw() as usize)?;
            Ok(Self { device, dxgi })
        }
    }
}

/// The allocator hands a surface back only after the asynchronous MFT
/// releases it. A capture lease, by contrast, ends as soon as encode returns.
pub(super) struct Pool {
    allocator: IMFVideoSampleAllocatorEx,
    availability: IMFVideoSampleAllocatorCallback,
    manager: Manager,
    width: u32,
    height: u32,
}

impl Pool {
    const SIZE: u32 = super::MAX_SKEW as u32 + 1;

    pub(super) fn free(&self) -> Result<i32> {
        // SAFETY: a read-only query on the live sample allocator.
        unsafe { self.availability.GetFreeSampleCount() }
    }

    pub fn new(manager: Manager, input: &IMFMediaType, width: u32, height: u32) -> Result<Self> {
        // SAFETY: the requested IID owns one reference on success.
        unsafe {
            let mut raw = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
            if raw.is_null() {
                return Err(E_FAIL.into());
            }
            let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
            allocator.SetDirectXManager(&manager.dxgi)?;
            allocator.InitializeSampleAllocatorEx(Self::SIZE, Self::SIZE, None, input)?;
            let availability = allocator.cast()?;
            Ok(Self { allocator, availability, manager, width, height })
        }
    }

    pub fn input(&self, bytes: &[u8], source: Option<&GpuFrame>, stamp: Stamp) -> Result<IMFSample> {
        let (w, h) = (self.width, self.height);
        let len = w as usize * h as usize * 3 / 2;
        // AllocateSample can block for a full second when empty. Only this
        // encoder allocates, so a free slot cannot be stolen between calls.
        if self.free()? <= 0 {
            return Err(MF_E_SAMPLEALLOCATOR_EMPTY.into());
        }
        // SAFETY: both textures must be NV12, on this device, and cover the
        // box copied. The CPU path uploads both tightly packed planes.
        unsafe {
            let sample = self.allocator.AllocateSample()?;
            let dst = GpuFrame::surface(&sample, w, h)?;
            let device = &self.manager.device;
            let context = device.GetImmediateContext()?;
            let area = D3D11_BOX { right: w, bottom: h, back: 1, ..Default::default() };
            if let Some(src) = source {
                if (src.width, src.height) != (w, h)
                    || src.desc()?.Format != DXGI_FORMAT_NV12
                    || src.texture.GetDevice()? != *device
                {
                    return Err(invalid_pair());
                }
                context.CopySubresourceRegion(
                    &dst.texture,
                    dst.subresource,
                    0,
                    0,
                    0,
                    &src.texture,
                    src.subresource,
                    Some(&area),
                );
            } else {
                if bytes.len() != len || (dst.desc()?.Width, dst.desc()?.Height) != (w, h) {
                    return Err(invalid_pair());
                }
                context.UpdateSubresource(&dst.texture, dst.subresource, None, bytes.as_ptr().cast(), w, len as u32);
            }
            device.GetDeviceRemovedReason()?;
            sample.GetBufferByIndex(0)?.SetCurrentLength(len as u32)?;
            sample.SetSampleTime(stamp.time)?;
            sample.SetSampleDuration(stamp.duration)?;
            Ok(sample)
        }
    }
}

/// A reference to the texture alone doesn't stop a decoder from writing
/// another picture into its array slice. Hold the actual sample until the
/// last use (including deferred presentation), then allow MF to recycle it.
struct Lease {
    _sample: IMFSample,
    _runtime: Arc<Runtime>,
}

// SAFETY: the sample is free-threaded, immutable and used only for Release.
unsafe impl Send for Lease {}
unsafe impl Sync for Lease {}

#[derive(Clone)]
pub struct GpuFrame {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) subresource: u32,
    pub width: u32,
    pub height: u32,
    lease: Option<Arc<dyn Send + Sync>>,
}

impl GpuFrame {
    pub(crate) fn new(texture: ID3D11Texture2D, subresource: u32, width: u32, height: u32) -> Self {
        Self { texture, subresource, width, height, lease: None }
    }

    pub(crate) fn with_lease(mut self, lease: Arc<dyn Send + Sync>) -> Self {
        self.lease = Some(lease);
        self
    }

    pub(super) fn surface(sample: &IMFSample, width: u32, height: u32) -> Result<Self> {
        // SAFETY: GetResource returns one owned reference for the requested IID.
        unsafe {
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            if raw.is_null() {
                return Err(E_FAIL.into());
            }
            let frame = Self::new(ID3D11Texture2D::from_raw(raw), buffer.GetSubresourceIndex()?, width, height);
            if frame.desc()?.Format != DXGI_FORMAT_NV12 {
                return Err(invalid_pair());
            }
            Ok(frame)
        }
    }

    pub(super) fn decoded(sample: &IMFSample, runtime: &Arc<Runtime>, width: u32, height: u32) -> Result<Self> {
        Ok(Self::surface(sample, width, height)?
            .with_lease(Arc::new(Lease { _sample: sample.clone(), _runtime: runtime.clone() })))
    }

    pub(super) fn desc(&self) -> Result<D3D11_TEXTURE2D_DESC> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: live resource, valid output descriptor.
        unsafe {
            self.texture.GetDevice()?.GetDeviceRemovedReason()?;
            self.texture.GetDesc(&mut d);
        }
        if d.MipLevels != 1
            || d.SampleDesc.Count != 1
            || self.subresource >= d.ArraySize
            || self.width == 0
            || self.height == 0
            || self.width > d.Width
            || self.height > d.Height
            || (d.Format == DXGI_FORMAT_NV12 && (self.width | self.height | d.Width | d.Height) & 1 != 0)
        {
            return Err(invalid_pair());
        }
        Ok(d)
    }
}
