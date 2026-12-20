//! Compose a visible host cursor without reading back a desktop. Upload only
//! the icon on a shape change, save its footprint on the GPU, then restore it
//! after the video blit so pointer-only updates never leave a trail.

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, POINT};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Gdi::GdiFlush;
use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx, HCURSOR, HICON};
use windows::core::{Interface, Result, s};

use super::{Canvas, icon_info, video};

pub(super) struct Overlay {
    lock: ID3D11Multithread,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    icon: Option<Icon>,
}

struct Icon {
    cursor: HCURSOR,
    hotspot: POINT,
    width: i32,
    height: i32,
    saved: ID3D11Texture2D,
    views: [Option<ID3D11ShaderResourceView>; 2],
}

impl Icon {
    fn new(device: &ID3D11Device, cursor: HCURSOR) -> Result<Self> {
        let (hotspot, width, height) = icon_info(cursor);
        if !(1..=512).contains(&width) || !(1..=512).contains(&height) {
            return Err(E_INVALIDARG.into());
        }
        let (w, h) = (width as u32, height as u32);
        let mut canvas = Canvas::new(w, 2 * h)?;
        let row = w * 4;
        canvas.pixels()[..(row * h) as usize].fill(0);
        canvas.pixels()[(row * h) as usize..].fill(255);
        // SAFETY: the two draws cover disjoint halves of our own DIB. Flush
        // GDI before creating the texture with its tightly packed pixels.
        unsafe {
            for y in [0, height] {
                DrawIconEx(canvas.dc, 0, y, HICON(cursor.0), width, height, 0, None, DI_NORMAL)?;
            }
            GdiFlush().ok()?;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: canvas.pixels().as_ptr().cast(),
                SysMemPitch: row,
                SysMemSlicePitch: 0,
            };
            let (mut saved, mut icon) = (None, None);
            device.CreateTexture2D(&desc, None, Some(&mut saved))?;
            device.CreateTexture2D(&D3D11_TEXTURE2D_DESC { Height: 2 * h, ..desc }, Some(&data), Some(&mut icon))?;
            let saved = saved.ok_or(E_FAIL)?;
            let icon = icon.ok_or(E_FAIL)?;
            let mut views = [None, None];
            device.CreateShaderResourceView(&saved, None, Some(&mut views[0]))?;
            device.CreateShaderResourceView(&icon, None, Some(&mut views[1]))?;
            Ok(Self { cursor, hotspot, width, height, saved, views })
        }
    }
}

impl Overlay {
    pub(super) fn new(device: &ID3D11Device) -> Result<Self> {
        let shader = include_bytes!("cursor.hlsl");
        let (mut vertex, mut pixel) = (None, None);
        // SAFETY: local shader bytecode, no class linkage.
        unsafe {
            let lock = device.GetImmediateContext()?.cast()?;
            device.CreateVertexShader(&video::compile(shader, s!("vertex"), s!("vs_4_0"))?, None, Some(&mut vertex))?;
            device.CreatePixelShader(&video::compile(shader, s!("pixel"), s!("ps_4_0"))?, None, Some(&mut pixel))?;
            Ok(Self { lock, vertex: vertex.unwrap(), pixel: pixel.unwrap(), icon: None })
        }
    }

    pub(super) fn draw(
        &mut self,
        desktop: &ID3D11Texture2D,
        cursor: HCURSOR,
        at: POINT,
        blit: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        // SAFETY: the caller owns the desktop texture, and the codec enabled
        // context protection. Both copies are clipped to the same rectangle.
        unsafe {
            let device = desktop.GetDevice()?;
            if self.icon.as_ref().is_none_or(|i| i.cursor != cursor) {
                self.icon = Some(Icon::new(&device, cursor)?);
            }
            let icon = self.icon.as_ref().unwrap();
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            desktop.GetDesc(&mut desc);
            let (x, y) = (at.x - icon.hotspot.x, at.y - icon.hotspot.y);
            let (left, top) = (x.max(0), y.max(0));
            let (right, bottom) = ((x + icon.width).min(desc.Width as i32), (y + icon.height).min(desc.Height as i32));
            if right <= left || bottom <= top {
                return blit();
            }
            let rect = |dx, dy| D3D11_BOX {
                left: (left - dx) as u32,
                top: (top - dy) as u32,
                front: 0,
                right: (right - dx) as u32,
                bottom: (bottom - dy) as u32,
                back: 1,
            };
            let ctx = device.GetImmediateContext()?;
            let mut target = None;
            device.CreateRenderTargetView(desktop, None, Some(&mut target))?;
            ctx.CopySubresourceRegion(
                &icon.saved,
                0,
                (left - x) as u32,
                (top - y) as u32,
                0,
                desktop,
                0,
                Some(&rect(0, 0)),
            );
            {
                let _guard = video::enter(&self.lock);
                ctx.OMSetRenderTargets(Some(&[target]), None);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: x as f32,
                    TopLeftY: y as f32,
                    Width: icon.width as f32,
                    Height: icon.height as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                ctx.VSSetShader(&self.vertex, None);
                ctx.PSSetShader(&self.pixel, None);
                ctx.PSSetShaderResources(0, Some(&icon.views));
                ctx.Draw(3, 0);
                ctx.PSSetShaderResources(0, Some(&[None, None]));
                ctx.OMSetRenderTargets(None, None);
            }
            let result = blit();
            ctx.CopySubresourceRegion(desktop, 0, left as u32, top as u32, 0, &icon.saved, 0, Some(&rect(x, y)));
            result
        }
    }
}
