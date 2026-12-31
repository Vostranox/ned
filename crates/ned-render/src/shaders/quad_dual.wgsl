// SPDX-License-Identifier: GPL-3.0-or-later AND Apache-2.0 AND MIT
// Copyright (C) 2026 Vostranox

// Blend each LCD channel as src + dst * (1 - cover). Contrast uses overall brightness,
// but gamma correction uses each channel's own brightness.
//
// The three-channel functions are ported from Zed's gpui_wgpu (crates/gpui_wgpu/src/shaders.wgsl at
// 784e431c; Apache-2.0, Copyright 2022-2026 Zed Industries, Inc.), which took them from Windows
// Terminal's src/renderer/atlas/dwrite.hlsl at 1283c0f5 (MIT, Copyright (c) Microsoft Corporation);
// docs/legal/THIRD_PARTY.d/text-rendering.md.

fn enhance_contrast3(a: vec3<f32>, k: f32) -> vec3<f32> {
    return a * (k + 1.0) / (a * k + 1.0);
}

fn apply_alpha_correction3(a: vec3<f32>, b: vec3<f32>, g: vec4<f32>) -> vec3<f32> {
    let brightness_adjustment = g.x * b + g.y;
    let correction = brightness_adjustment * a + (g.z * b + g.w);
    return a + a * (1.0 - a) * correction;
}

struct Blended {
    @location(0) @blend_src(0) color: vec4<f32>,
    @location(0) @blend_src(1) cover: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, inst: Instance) -> VsOut {
    if ((inst.kind & 0xffu) != KIND_LCD) {
        return culled();
    }
    return vertex(vi, inst);
}

@fragment
fn fs_main(in: VsOut) -> Blended {
    let texel = vec2<i32>(floor(in.texel));
    var coverage = textureLoad(rgba_atlas, texel, i32(in.kind >> 8u), 0).rgb;
    if (globals.bgr != 0u) {
        coverage = coverage.bgr;
    }
    let contrasted = enhance_contrast3(coverage, light_on_dark_contrast(globals.contrast.y, in.color.rgb));
    let a = apply_alpha_correction3(contrasted, in.color.rgb, globals.gamma_ratios) * in.color.a;
    let mean = (a.r + a.g + a.b) / 3.0;
    return Blended(vec4<f32>(in.color.rgb * a, mean), vec4<f32>(a, mean));
}
