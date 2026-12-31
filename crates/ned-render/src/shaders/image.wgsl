// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

// image.rs clips the quad on the CPU. Filtering and blending both expect premultiplied sRGB.

struct Globals {
    size: vec2<f32>,
    origin: vec2<f32>,
};

// Bind group 0 stays bound from the quad pipeline.
@group(0) @binding(0) var<uniform> globals: Globals;

@group(1) @binding(0) var picture: texture_2d<f32>;
@group(1) @binding(1) var picture_sampler: sampler;

struct Instance {
    // The rectangle in target pixels: left, top, right, bottom.
    @location(0) dst: vec4<f32>,
    @location(1) uv: vec4<f32>,
};

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex: u32, instance: Instance) -> Varyings {
    let corner = vec2<f32>(f32(vertex & 1u), f32(vertex >> 1u));
    let px = mix(instance.dst.xy, instance.dst.zw, corner) + globals.origin;
    let size = max(globals.size, vec2<f32>(1.0, 1.0));
    var out: Varyings;
    out.position = vec4<f32>(px.x / size.x * 2.0 - 1.0, 1.0 - px.y / size.y * 2.0, 0.0, 1.0);
    out.uv = mix(instance.uv.xy, instance.uv.zw, corner);
    return out;
}

@fragment
fn fs_main(in: Varyings) -> @location(0) vec4<f32> {
    return textureSample(picture, picture_sampler, in.uv);
}
