//! One progressive blit: scale and convert between desktop BGRA and the
//! same studio-range BT.709 NV12 used by the software codec path.

use std::marker::PhantomData;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_RATIONAL,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED;
use windows::core::{Interface, PCSTR, Result};

pub(crate) fn compile(source: &[u8], entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code = None;
    // SAFETY: the shader is part of this binary. The blob lives through the copy.
    unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )?;
        let code = code.expect("D3DCompile succeeded");
        Ok(std::slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize()).to_vec())
    }
}

pub(crate) struct Guard<'a>(&'a ID3D11Multithread, PhantomData<*mut ()>);

pub(crate) fn enter(lock: &ID3D11Multithread) -> Guard<'_> {
    // SAFETY: paired with Leave in Drop on this thread.
    unsafe { lock.Enter() };
    Guard(lock, PhantomData)
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        // SAFETY: one Leave for the matching Enter.
        unsafe { self.0.Leave() };
    }
}

pub(crate) enum Conversion {
    ToNv12,
    ToBgra,
}

pub(crate) struct Processor {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    formats: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pub(crate) source: (u32, u32),
    pub(crate) target: (u32, u32),
}

impl Processor {
    pub(crate) fn new(
        device: &ID3D11Device,
        source: (u32, u32),
        target: (u32, u32),
        conversion: Conversion,
    ) -> Result<Self> {
        let rgb = (DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
        let yuv = (DXGI_FORMAT_NV12, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
        let (input, output) = match conversion {
            Conversion::ToNv12 => (rgb, yuv),
            Conversion::ToBgra => (yuv, rgb),
        };
        let rect = |(w, h)| RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        // Equal rates describe 1:1 processing, not a playback clock.
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: source.0,
            InputHeight: source.1,
            OutputFrameRate: rate,
            OutputWidth: target.0,
            OutputHeight: target.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: the context, enumerator and processor belong to this device.
        // The source rectangle excludes any alignment padding in DXVA surfaces.
        unsafe {
            let context: ID3D11VideoContext1 = device.GetImmediateContext()?.cast()?;
            let device: ID3D11VideoDevice = device.cast()?;
            let formats = device.CreateVideoProcessorEnumerator(&desc)?;
            if let Ok(caps) = formats.cast::<ID3D11VideoProcessorEnumerator1>()
                && !caps.CheckVideoProcessorFormatConversion(input.0, input.1, output.0, output.1)?.as_bool()
            {
                return Err(DXGI_ERROR_UNSUPPORTED.into());
            }
            let processor = device.CreateVideoProcessor(&formats, 0)?;
            context.VideoProcessorSetStreamFrameFormat(&processor, 0, desc.InputFrameFormat);
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, input.1);
            context.VideoProcessorSetOutputColorSpace1(&processor, output.1);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect(source)));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect(target)));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&rect(target)));
            Ok(Self { device, context, formats, processor, source, target })
        }
    }

    pub(crate) fn blit(&self, src: &ID3D11Texture2D, slice: u32, dst: &ID3D11Texture2D) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: views cover one mip and one valid slice; the stream owns the
        // input view through Blt, including failure. Never cache a back buffer
        // or hold a decoder surface past its sample lease.
        unsafe {
            src.GetDesc(&mut desc);
            if desc.MipLevels != 1
                || slice >= desc.ArraySize
                || desc.Width < self.source.0
                || desc.Height < self.source.1
            {
                return Err(E_INVALIDARG.into());
            }
            let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: slice },
                },
            };
            let output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let (mut from, mut to) = (None, None);
            self.device.CreateVideoProcessorInputView(src, &self.formats, &input, Some(&mut from))?;
            self.device.CreateVideoProcessorOutputView(dst, &self.formats, &output, Some(&mut to))?;
            let to = to.ok_or(E_FAIL)?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(from.ok_or(E_FAIL)?)),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(&self.processor, &to, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result
        }
    }
}
