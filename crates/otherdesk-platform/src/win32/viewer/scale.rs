//! Upscale only the latest picture, directly into the swap chain.
//! The CPU path stays available when shader or texture creation fails.
use crate::screen::Frame;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, Fxc::D3DCompile};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::{PCSTR, Result, s};

pub(super) struct Scaler {
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    source: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let source = include_bytes!("scale.hlsl");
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

impl Scaler {
    pub(super) fn new(device: &ID3D11Device) -> Result<Self> {
        let (mut vertex, mut pixel) = (None, None);
        // SAFETY: valid bytecode and output slots, no class linkage.
        unsafe {
            device.CreateVertexShader(&compile(s!("vertex"), s!("vs_4_0"))?, None, Some(&mut vertex))?;
            device.CreatePixelShader(&compile(s!("pixel"), s!("ps_4_0"))?, None, Some(&mut pixel))?;
        }
        Ok(Self { vertex: vertex.unwrap(), pixel: pixel.unwrap(), source: None })
    }

    pub(super) fn draw(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        frame: &Frame,
        target: &ID3D11Texture2D,
        size: (u32, u32),
    ) -> Result<()> {
        // SAFETY: all resources belong to this device. The source is tightly
        // packed BGRA. Release bindings before ResizeBuffers or the next upload.
        unsafe {
            if self.source.as_ref().is_none_or(|(w, h, ..)| (*w, *h) != (frame.width, frame.height)) {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: frame.width,
                    Height: frame.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let (mut tex, mut view) = (None, None);
                device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let tex = tex.unwrap();
                device.CreateShaderResourceView(&tex, None, Some(&mut view))?;
                self.source = Some((frame.width, frame.height, tex, view.unwrap()));
            }
            let (_, _, tex, view) = self.source.as_ref().unwrap();
            let mut rt = None;
            device.CreateRenderTargetView(target, None, Some(&mut rt))?;
            ctx.UpdateSubresource(tex, 0, None, frame.bgra.as_ptr().cast(), frame.width * 4, 0);
            ctx.OMSetRenderTargets(Some(&[rt]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: size.0 as f32,
                Height: size.1 as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vertex, None);
            ctx.PSSetShader(&self.pixel, None);
            ctx.PSSetShaderResources(0, Some(&[Some(view.clone())]));
            ctx.Draw(3, 0);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};

    #[test]
    fn shader_matches_cpu_including_edges() -> Result<()> {
        let (mut device, mut ctx) = (None, None);
        // SAFETY: off-screen textures only. Map after the GPU copy completes,
        // use the reported row pitch and unmap before reuse.
        unsafe {
            let create = |driver, d: &mut Option<ID3D11Device>, c: &mut Option<ID3D11DeviceContext>| {
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(d),
                    None,
                    Some(c),
                )
            };
            if create(D3D_DRIVER_TYPE_HARDWARE, &mut device, &mut ctx).is_err() {
                create(D3D_DRIVER_TYPE_WARP, &mut device, &mut ctx)?;
            }
            let (device, ctx) = (device.unwrap(), ctx.unwrap());
            let mut scaler = Scaler::new(&device)?;
            for (sw, sh, w, h) in [(64, 36, 96, 54), (31, 19, 99, 61), (32, 18, 127, 73)] {
                let mut frame = Frame::new(sw, sh);
                for (i, p) in frame.bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    p.copy_from_slice(&[(i * 13) as u8, (i * 71) as u8, (i * 127) as u8, 255]);
                }
                let expected = crate::screen::resize(&frame, w, h);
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
                let (mut out, mut staging) = (None, None);
                device.CreateTexture2D(&desc, None, Some(&mut out))?;
                device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Usage: D3D11_USAGE_STAGING,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        BindFlags: 0,
                        ..desc
                    },
                    None,
                    Some(&mut staging),
                )?;
                let (out, staging) = (out.unwrap(), staging.unwrap());
                scaler.draw(&device, &ctx, &frame, &out, (w, h))?;
                ctx.CopyResource(&staging, &out);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let mut max = 0;
                for (y, row) in expected.bgra.chunks_exact(w as usize * 4).enumerate() {
                    let got = std::slice::from_raw_parts(
                        mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                        row.len(),
                    );
                    max = max.max(row.iter().zip(got).map(|(a, b)| a.abs_diff(*b)).max().unwrap());
                }
                ctx.Unmap(&staging, 0);
                println!("{sw}x{sh} to {w}x{h}: max channel difference {max}");
                assert!(max <= 1);
            }
        }
        Ok(())
    }
}
