// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

// Draw LCD glyphs first so decorations and cursors stay above the text.

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, inst: Instance) -> VsOut {
    if ((inst.kind & 0xffu) == KIND_LCD) {
        return culled();
    }
    return vertex(vi, inst);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return shade(in);
}
