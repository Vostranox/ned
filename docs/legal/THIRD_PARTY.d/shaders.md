## Zed's gpui_wgpu shaders (Apache-2.0)

Source: https://github.com/zed-industries/zed, crates/gpui_wgpu/src/shaders.wgsl, commit
784e431c42c5c6ef2f10da9b20503a5e8f506df9 (Copyright 2022-2026 Zed Industries, Inc.). Modified: the rounded
rectangle's signed distance (`quad_sdf_impl`) and the shadow's gaussian blur (`gaussian`, `erf`,
`blur_along_x`, `fs_shadow`) ported into ned's one quad shader as the `RoundRect` and `Shadow` kinds, with one
radius for all four corners, the border's colour and width in the instance's texel field, and ned's
premultiplied sRGB output for the modern look.

- `crates/ned-render/src/shaders/quad.wgsl`
