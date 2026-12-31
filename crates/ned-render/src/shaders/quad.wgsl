// SPDX-License-Identifier: GPL-3.0-or-later AND Apache-2.0 AND MIT
// Copyright (C) 2026 Vostranox

// Blend sRGB values on a non-sRGB target to keep theme colours exact in both windows and PNGs.
// Correct coverage before blending so light text on dark backgrounds stays legible.
//
// Dual-source blending halves fragment dispatch on Intel GPUs, so only LCD glyphs use it.
//
// The rounded rectangle's distance and the shadow's gaussian are ported from Zed's gpui_wgpu
// (`crates/gpui_wgpu/src/shaders.wgsl` at 784e431c: `quad_sdf_impl`, `gaussian`, `erf`, `blur_along_x`,
// `fs_shadow`; Apache-2.0, Copyright 2022-2026 Zed Industries, Inc.; docs/legal/THIRD_PARTY.d/shaders.md),
// with one radius for all four corners.
// The text contrast and gamma code is ported from Zed's gpui_wgpu at the same path and commit
// (`color_brightness`, `light_on_dark_contrast`, `enhance_contrast`, `apply_alpha_correction`,
// `apply_contrast_and_gamma_correction` and their three-channel twins, `fs_mono_sprite`'s and
// `fs_subpixel_sprite`'s use of them), which adapted it from Windows Terminal's
// `src/renderer/atlas/dwrite.hlsl` at 1283c0f5 (MIT, Copyright (c) Microsoft Corporation;
// docs/legal/THIRD_PARTY.d/text-rendering.md).

struct Globals {
    // The target's size in physical pixels.
    size: vec2<f32>,
    // Window padding in target pixels.
    origin: vec2<f32>,
    gamma_ratios: vec4<f32>,
    // `font.contrast` (grayscale glyphs) and `font.subpixel_contrast` (LCD glyphs).
    contrast: vec2<f32>,
    bgr: u32,
    spinner: u32,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var mask_atlas: texture_2d_array<f32>;
@group(0) @binding(2) var rgba_atlas: texture_2d_array<f32>;

const KIND_MASK: u32 = 1u;
const KIND_COLOR: u32 = 2u;
const KIND_ROUND_RECT: u32 = 3u;
const KIND_SHADOW: u32 = 4u;
const KIND_TEXT: u32 = 5u;
const KIND_LCD: u32 = 6u;
const KIND_SPINNER: u32 = 7u;

// Must match SHADOW_REACH in quad.rs (blur radii).
const SHADOW_REACH: f32 = 3.0;

const PI: f32 = 3.1415926;

struct Instance {
    // x, y, width, height in physical pixels from the top-left corner.
    @location(0) rect: vec4<f32>,
    // Glyphs use atlas x, y, width, height. Rounded rectangles use radius, border width
    // and border colour (low then high half). Shadows use radius and blur radius.
    @location(1) uv: vec4<u32>,
    // RGBA8, red in the low byte, straight alpha.
    @location(2) color: u32,
    // The kind in the low byte, a glyph's atlas page above it.
    @location(3) kind: u32,
};

struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) texel: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) kind: u32,
    @location(3) @interpolate(flat) rect: vec4<f32>,
    @location(4) @interpolate(flat) params: vec4<u32>,
};

fn vertex(vi: u32, inst: Instance) -> VsOut {
    let corner = vec2<f32>(f32(vi & 1u), f32(vi >> 1u));
    let rect = vec4<f32>(inst.rect.xy + globals.origin, inst.rect.zw);
    let px = rect.xy + corner * rect.zw;
    var out: VsOut;
    out.position = vec4<f32>(px.x / globals.size.x * 2.0 - 1.0, 1.0 - px.y / globals.size.y * 2.0, 0.0, 1.0);
    out.texel = vec2<f32>(inst.uv.xy) + corner * vec2<f32>(inst.uv.zw);
    out.color = unpack4x8unorm(inst.color);
    out.kind = inst.kind;
    out.rect = rect;
    // Recover the original rounded rectangle for distance calculations.
    if ((inst.kind & 0xffu) == KIND_ROUND_RECT) {
        let above = f32((inst.kind >> 8u) & 0xfffu);
        let below = f32(inst.kind >> 20u);
        out.rect.y -= above;
        out.rect.w += above + below;
    } else if ((inst.kind & 0xffu) == KIND_SPINNER) {
        // Six columns per sheet. The high bits hold the height before clipping.
        out.texel += vec2<f32>(f32((globals.spinner % 6u) * inst.uv.z),
                              f32((globals.spinner / 6u) * (inst.kind >> 16u)));
        out.kind = (inst.kind & 0xff00u) | KIND_MASK;
    }
    out.params = inst.uv;
    return out;
}

// Collapse all four vertices offscreen to leave the instance for the other pipeline.
fn culled() -> VsOut {
    var out: VsOut;
    out.position = vec4<f32>(2.0, 2.0, 0.0, 1.0);
    return out;
}

// Measure from the centre. Distances are negative inside.
fn rounded_distance(p: vec2<f32>, half: vec2<f32>, radius: f32) -> f32 {
    let corner_to_point = abs(p) - half + vec2<f32>(radius);
    if (radius == 0.0) {
        return max(corner_to_point.x, corner_to_point.y);
    }
    let outside = length(max(vec2<f32>(0.0), corner_to_point));
    let inside = min(0.0, max(corner_to_point.x, corner_to_point.y));
    return outside + inside - radius;
}

fn round_rect(in: VsOut) -> vec4<f32> {
    let half = in.rect.zw * 0.5;
    let p = in.position.xy - (in.rect.xy + half);
    let radius = min(f32(in.params.x), min(half.x, half.y));
    let width = f32(in.params.y);
    let outer = clamp(0.5 - rounded_distance(p, half, radius), 0.0, 1.0);
    var color = in.color;
    if (width > 0.0) {
        let border = unpack4x8unorm(in.params.z | (in.params.w << 16u));
        let inner_half = max(half - vec2<f32>(width), vec2<f32>(0.0));
        let inner = rounded_distance(p, inner_half, max(radius - width, 0.0));
        color = mix(color, border, clamp(0.5 + inner, 0.0, 1.0));
    }
    let a = color.a * outer;
    return vec4<f32>(color.rgb * a, a);
}

fn gaussian(x: f32, sigma: f32) -> f32 {
    return exp(-(x * x) / (2.0 * sigma * sigma)) / (sqrt(2.0 * PI) * sigma);
}

// An approximation of the error function, for the gaussian's integral.
fn erf(v: vec2<f32>) -> vec2<f32> {
    let s = sign(v);
    let a = abs(v);
    let r1 = 1.0 + (0.278393 + (0.230389 + (0.000972 + 0.078108 * a) * a) * a) * a;
    let r2 = r1 * r1;
    return s - s / (r2 * r2);
}

fn blur_along_x(x: f32, y: f32, sigma: f32, corner: f32, half: vec2<f32>) -> f32 {
    let delta = min(half.y - corner - abs(y), 0.0);
    let curved = half.x - corner + sqrt(max(0.0, corner * corner - delta * delta));
    let integral = 0.5 + 0.5 * erf((x + vec2<f32>(-curved, curved)) * (sqrt(0.5) / sigma));
    return integral.y - integral.x;
}

fn shadow(in: VsOut) -> vec4<f32> {
    let sigma = max(f32(in.params.y), 0.5);
    let reach = SHADOW_REACH * f32(in.params.y);
    let half = in.rect.zw * 0.5 - vec2<f32>(reach);
    let p = in.position.xy - (in.rect.xy + in.rect.zw * 0.5);
    let corner = min(f32(in.params.x), min(half.x, half.y));
    // Truncate the Gaussian at three sigmas.
    let low = p.y - half.y;
    let high = p.y + half.y;
    let start = clamp(-3.0 * sigma, low, high);
    let end = clamp(3.0 * sigma, low, high);
    let step = (end - start) / 4.0;
    var y = start + step * 0.5;
    var alpha = 0.0;
    for (var i = 0; i < 4; i += 1) {
        alpha += blur_along_x(p.x, p.y - y, sigma, corner, half) * gaussian(y, sigma) * step;
        y += step;
    }
    let a = in.color.a * alpha;
    return vec4<f32>(in.color.rgb * a, a);
}

// Rec. 601 luma.
fn color_brightness(color: vec3<f32>) -> f32 {
    return dot(color, vec3<f32>(0.30, 0.59, 0.11));
}

// Text of `color` gets the full contrast boost up to a brightness of 0.5 and none from 0.75.
fn light_on_dark_contrast(enhanced: f32, color: vec3<f32>) -> f32 {
    return enhanced * saturate(4.0 * (0.75 - color_brightness(color)));
}

fn enhance_contrast(a: f32, k: f32) -> f32 {
    return a * (k + 1.0) / (a * k + 1.0);
}

fn apply_alpha_correction(a: f32, b: f32, g: vec4<f32>) -> f32 {
    let brightness_adjustment = g.x * b + g.y;
    let correction = brightness_adjustment * a + (g.z * b + g.w);
    return a + a * (1.0 - a) * correction;
}

fn corrected(coverage: f32, color: vec3<f32>, contrast: f32) -> f32 {
    let contrasted = enhance_contrast(coverage, light_on_dark_contrast(contrast, color));
    return apply_alpha_correction(contrasted, color_brightness(color), globals.gamma_ratios);
}

fn shade(in: VsOut) -> vec4<f32> {
    // Pixel-aligned glyphs put texel coordinates at texel centres, so no sampler is needed.
    let texel = vec2<i32>(floor(in.texel));
    let page = i32(in.kind >> 8u);
    switch in.kind & 0xffu {
        case KIND_MASK: {
            let a = textureLoad(mask_atlas, texel, page, 0).r * in.color.a;
            return vec4<f32>(in.color.rgb * a, a);
        }
        case KIND_TEXT: {
            let coverage = textureLoad(mask_atlas, texel, page, 0).r;
            let a = corrected(coverage, in.color.rgb, globals.contrast.x) * in.color.a;
            return vec4<f32>(in.color.rgb * a, a);
        }
        case KIND_COLOR: {
            // The colour glyphs' texels are premultiplied.
            return textureLoad(rgba_atlas, texel, page, 0) * in.color.a;
        }
        case KIND_ROUND_RECT: {
            return round_rect(in);
        }
        case KIND_SHADOW: {
            return shadow(in);
        }
        default: {
            return vec4<f32>(in.color.rgb * in.color.a, in.color.a);
        }
    }
}
