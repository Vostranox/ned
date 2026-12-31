// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::Graphics::SizeInt32;
use windows::UI::Composition::{CompositionStretch, CompositionSurfaceBrush, Compositor};
use windows::Win32::Foundation::{E_UNEXPECTED, POINT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Composition::{ICompositionDrawingSurfaceInterop, ICompositorInterop};
use windows::core::{Interface, Result};

pub(super) fn brush(compositor: &Compositor) -> Result<CompositionSurfaceBrush> {
    const SIDE: usize = 64;
    let mut device = None;
    let mut context = None;
    let interop: ICompositorInterop = compositor.cast()?;
    // SAFETY: the two output slots remain valid for device creation.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device = device.ok_or(E_UNEXPECTED)?;
    let context = context.ok_or(E_UNEXPECTED)?;
    // SAFETY: the same device owns the context used for the upload.
    let graphics = unsafe { interop.CreateGraphicsDevice(&device)? };
    let surface = graphics.CreateDrawingSurface2(
        SizeInt32 {
            Width: SIDE as i32,
            Height: SIDE as i32,
        },
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        DirectXAlphaMode::Premultiplied,
    )?;
    let mut seed = 0x5deece66du64;
    let pixels: [[u8; 4]; SIDE * SIDE] = std::array::from_fn(|_| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        // Premultiplied channels cannot exceed the alpha of 5.
        let gray = ((seed >> 32) % 6) as u8;
        [gray, gray, gray, 5]
    });
    let drawing: ICompositionDrawingSurfaceInterop = surface.cast()?;
    let mut offset = POINT::default();
    // SAFETY: the offset addresses the tile's allocated rectangle in the texture atlas. The slice
    // contains exactly SIDE rows of SIDE four-byte pixels. EndDraw also runs if the cast fails.
    unsafe {
        let dxgi: IDXGISurface = drawing.BeginDraw(None, &mut offset)?;
        let uploaded = dxgi.cast::<ID3D11Texture2D>().map(|texture| {
            let region = D3D11_BOX {
                left: offset.x as u32,
                top: offset.y as u32,
                front: 0,
                right: offset.x as u32 + SIDE as u32,
                bottom: offset.y as u32 + SIDE as u32,
                back: 1,
            };
            context.UpdateSubresource(
                &texture,
                0,
                Some(&region),
                pixels.as_ptr().cast(),
                (4 * SIDE) as u32,
                0,
            );
        });
        drop(dxgi);
        drawing.EndDraw()?;
        uploaded?;
    }
    let brush = compositor.CreateSurfaceBrushWithSurface(&surface)?;
    brush.SetStretch(CompositionStretch::None)?;
    Ok(brush)
}
