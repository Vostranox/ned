// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Direct2D effect descriptions consumed by Windows.UI.Composition.

use windows::Foundation::{IPropertyValue, PropertyValue};
use windows::Graphics::Effects::{
    IGraphicsEffect, IGraphicsEffect_Impl, IGraphicsEffectSource, IGraphicsEffectSource_Impl,
};
use windows::UI::Color;
use windows::UI::Composition::{
    CompositionEffectBrush, CompositionEffectSourceParameter, CompositionSurfaceBrush, Compositor,
};
use windows::Win32::Foundation::{E_BOUNDS, E_INVALIDARG, E_NOTIMPL};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_BLEND_MODE_COLOR, D2D1_BLEND_MODE_MULTIPLY, D2D1_BORDER_MODE_HARD,
};
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1Blend, CLSID_D2D1Border, CLSID_D2D1GaussianBlur, D2D1_BORDER_EDGE_MODE_WRAP,
    D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED,
};
use windows::Win32::System::WinRT::Graphics::Direct2D::{
    GRAPHICS_EFFECT_PROPERTY_MAPPING, IGraphicsEffectD2D1Interop, IGraphicsEffectD2D1Interop_Impl,
};
use windows::core::{GUID, HSTRING, IInspectable, Interface, PCWSTR, Result, implement};

use crate::gui::blur::Material;

#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct Effect {
    id: GUID,
    properties: Vec<IInspectable>,
    inputs: Vec<IGraphicsEffectSource>,
}

impl IGraphicsEffectSource_Impl for Effect_Impl {}
impl IGraphicsEffect_Impl for Effect_Impl {
    fn Name(&self) -> Result<HSTRING> {
        Ok(HSTRING::new())
    }
    fn SetName(&self, _: &HSTRING) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IGraphicsEffectD2D1Interop_Impl for Effect_Impl {
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(self.id)
    }
    fn GetNamedPropertyMapping(
        &self,
        _: &PCWSTR,
        _: *mut u32,
        _: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        // The brush has no animatable properties.
        Err(E_INVALIDARG.into())
    }
    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(self.properties.len() as u32)
    }
    fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
        self.properties.get(index as usize).ok_or(E_BOUNDS)?.cast()
    }
    fn GetSourceCount(&self) -> Result<u32> {
        Ok(self.inputs.len() as u32)
    }
    fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
        self.inputs
            .get(index as usize)
            .cloned()
            .ok_or_else(|| E_BOUNDS.into())
    }
}

fn input(name: &str) -> Result<IGraphicsEffectSource> {
    CompositionEffectSourceParameter::Create(&name.into())?.cast()
}

fn node(
    id: GUID,
    properties: Vec<IInspectable>,
    inputs: Vec<IGraphicsEffectSource>,
) -> IGraphicsEffectSource {
    Effect {
        id,
        properties,
        inputs,
    }
    .into()
}

pub(super) fn brush(
    compositor: &Compositor,
    material: Material,
    noise: &CompositionSurfaceBrush,
) -> Result<CompositionEffectBrush> {
    let uint = PropertyValue::CreateUInt32;
    let blur = node(
        CLSID_D2D1GaussianBlur,
        vec![
            PropertyValue::CreateSingle(material.radius.min(250.0))?,
            uint(D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED.0 as u32)?,
            uint(D2D1_BORDER_MODE_HARD.0 as u32)?,
        ],
        vec![input("Desktop")?],
    );
    // Windows Composition maps D2D's Color blend mode to the XAML acrylic luminosity blend.
    let luminosity = node(
        CLSID_D2D1Blend,
        vec![uint(D2D1_BLEND_MODE_COLOR.0 as u32)?],
        vec![blur, input("Luminosity")?],
    );
    let wrap = uint(D2D1_BORDER_EDGE_MODE_WRAP.0 as u32)?;
    let grain = node(CLSID_D2D1Border, vec![wrap.clone(), wrap], vec![input("Noise")?]);
    let acrylic = node(
        CLSID_D2D1Blend,
        vec![uint(D2D1_BLEND_MODE_MULTIPLY.0 as u32)?],
        vec![luminosity, grain],
    );
    let factory = compositor.CreateEffectFactory(&acrylic.cast::<IGraphicsEffect>()?)?;
    let brush = factory.CreateBrush()?;
    brush.SetSourceParameter(&"Desktop".into(), &compositor.CreateHostBackdropBrush()?)?;
    // The swapchain supplies the final theme tint at frame.opacity, including the colours of
    // highlighted rows. Applying that tint here as well would darken every translucent background.
    let tint = compositor.CreateColorBrushWithColor(luminosity_color(material))?;
    brush.SetSourceParameter(&"Luminosity".into(), &tint)?;
    brush.SetSourceParameter(&"Noise".into(), noise)?;
    Ok(brush)
}

/// AcrylicBrush bounds the HSV value of its luminosity layer so details survive black and white tints.
fn luminosity_color(material: Material) -> Color {
    let (r, g, b) = material.tint;
    let peak = f32::from(r.max(g).max(b));
    let value = peak.clamp(0.125 * 255.0, 0.965 * 255.0);
    let channel = |c| {
        if peak == 0.0 {
            value
        } else {
            f32::from(c) * value / peak
        }
        .round() as u8
    };
    let opacity = (0.15 + 0.88 * f32::from(material.opacity) / 100.0).min(1.0);
    Color {
        A: (255.0 * opacity).round() as u8,
        R: channel(r),
        G: channel(g),
        B: channel(b),
    }
}
