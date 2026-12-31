## Zed's gpui text rendering (Apache-2.0)

Source: https://github.com/zed-industries/zed, crates/gpui_wgpu/src/shaders.wgsl, shaders_subpixel.wgsl,
cosmic_text_system.rs, wgpu_renderer.rs and crates/gpui/src/platform.rs, commit
784e431c42c5c6ef2f10da9b20503a5e8f506df9 (Copyright 2022-2026 Zed Industries, Inc.). Modified: the coverage
correction (`color_brightness`, `light_on_dark_contrast`, `enhance_contrast`, `apply_alpha_correction`,
`apply_contrast_and_gamma_correction` and their three-channel twins) ported into ned's one quad shader for
its grayscale and LCD glyph kinds, its uniforms from the `font.*` options instead of `ZED_FONTS_*`
variables; `get_gamma_correction_ratios` ported to Rust; the subpixel sprite's pipeline and its
dual-source output (`fs_subpixel_sprite`) drawn from ned's own quad instances, the pipeline's vertex
entry keeping only the LCD glyphs; the swash settings (hinting, `Format::subpixel_bgra`'s offsets, four horizontal
subpixel variants, the BGR swap in the shader) reimplemented in ned's rasterizer and painter.

- `crates/ned-render/src/shaders/quad.wgsl`
- `crates/ned-render/src/shaders/quad_dual.wgsl`
- `crates/ned-render/src/pipelines.rs`
- `crates/ned-render/src/glyph.rs`
- `crates/ned-render/src/paint.rs`

## Windows Terminal's DirectWrite gamma correction (MIT)

Source: https://github.com/microsoft/terminal, src/renderer/atlas/dwrite.hlsl and dwrite.cpp, commit
1283c0f5b99a2961673249fa77c6b986efb5086c (Copyright (c) Microsoft Corporation), as Zed adapted it (above).
Modified: ported to WGSL and Rust through Zed's adaptation.

- `crates/ned-render/src/shaders/quad.wgsl`
- `crates/ned-render/src/pipelines.rs`
