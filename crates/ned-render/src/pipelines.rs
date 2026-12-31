// SPDX-License-Identifier: GPL-3.0-or-later AND Apache-2.0 AND MIT
// Copyright (C) 2026 Vostranox

//! Only LCD glyphs use dual-source blending. On Intel Meteor Lake it halves fragment throughput.
//! Both pipelines see the same glyphs. The LCD pipeline draws its glyphs first and the quad pipeline skips them.

use ned_display::{SubpixelOrder, TextRendering};

use crate::image::ImageInstance;
use crate::quad::Quad;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Globals {
    /// Width and height in physical pixels.
    pub size: [f32; 2],
    /// Frame origin in the target, including window padding.
    pub origin: [f32; 2],
    pub gamma_ratios: [f32; 4],
    /// `font.contrast` and `font.subpixel_contrast`.
    pub contrast: [f32; 2],
    pub bgr: u32,
    /// Cell index in the shared spinner sheet.
    pub spinner: u32,
}

impl Globals {
    pub fn new(size: (u32, u32), origin: (u32, u32), text: &TextRendering) -> Globals {
        Globals {
            size: [size.0.max(1) as f32, size.1.max(1) as f32],
            origin: [origin.0 as f32, origin.1 as f32],
            gamma_ratios: gamma_ratios(text.gamma),
            contrast: [text.contrast.max(0.0), text.subpixel_contrast.max(0.0)],
            bgr: u32::from(text.subpixel_order == SubpixelOrder::Bgr),
            spinner: 0,
        }
    }
}

/// The coverage correction's ratios for the display gamma `gamma`, 1.0–2.2 by tenths (the shader's
/// `apply_alpha_correction`): Windows Terminal's table (`src/renderer/atlas/dwrite.cpp` at 1283c0f5, MIT,
/// Copyright (c) Microsoft Corporation), ported from Zed's `get_gamma_correction_ratios`
/// (`crates/gpui/src/platform.rs` at 784e431c, Apache-2.0) does it.
pub(crate) fn gamma_ratios(gamma: f32) -> [f32; 4] {
    const RATIOS: [[f32; 4]; 13] = [
        [0.0000 / 4.0, 0.0000 / 4.0, 0.0000 / 4.0, 0.0000 / 4.0], // gamma = 1.0
        [0.0166 / 4.0, -0.0807 / 4.0, 0.2227 / 4.0, -0.0751 / 4.0], // gamma = 1.1
        [0.0350 / 4.0, -0.1760 / 4.0, 0.4325 / 4.0, -0.1370 / 4.0], // gamma = 1.2
        [0.0543 / 4.0, -0.2821 / 4.0, 0.6302 / 4.0, -0.1876 / 4.0], // gamma = 1.3
        [0.0739 / 4.0, -0.3963 / 4.0, 0.8167 / 4.0, -0.2287 / 4.0], // gamma = 1.4
        [0.0933 / 4.0, -0.5161 / 4.0, 0.9926 / 4.0, -0.2616 / 4.0], // gamma = 1.5
        [0.1121 / 4.0, -0.6395 / 4.0, 1.1588 / 4.0, -0.2877 / 4.0], // gamma = 1.6
        [0.1300 / 4.0, -0.7649 / 4.0, 1.3159 / 4.0, -0.3080 / 4.0], // gamma = 1.7
        [0.1469 / 4.0, -0.8911 / 4.0, 1.4644 / 4.0, -0.3234 / 4.0], // gamma = 1.8
        [0.1627 / 4.0, -1.0170 / 4.0, 1.6051 / 4.0, -0.3347 / 4.0], // gamma = 1.9
        [0.1773 / 4.0, -1.1420 / 4.0, 1.7385 / 4.0, -0.3426 / 4.0], // gamma = 2.0
        [0.1908 / 4.0, -1.2652 / 4.0, 1.8650 / 4.0, -0.3476 / 4.0], // gamma = 2.1
        [0.2031 / 4.0, -1.3864 / 4.0, 1.9851 / 4.0, -0.3501 / 4.0], // gamma = 2.2
    ];
    const NORM13: f32 = (0x10000 as f64 / (255.0 * 255.0) * 4.0) as f32;
    const NORM24: f32 = (0x100 as f64 / 255.0 * 4.0) as f32;
    let index = ((gamma * 10.0).round() as usize).clamp(10, 22) - 10;
    let [a, b, c, d] = RATIOS[index];
    [a * NORM13, b * NORM24, c * NORM13, d * NORM24]
}

pub(crate) struct Pipelines {
    pub layout: wgpu::BindGroupLayout,
    pub quad: wgpu::RenderPipeline,
    lcd: Option<wgpu::RenderPipeline>,
    backdrop: Option<wgpu::RenderPipeline>,
    format: wgpu::TextureFormat,
}

impl Pipelines {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat, lcd: bool) -> Pipelines {
        let layout = bind_group_layout(device);
        let premultiplied = wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING;
        let quad = quad_pipeline(device, &layout, format, false, premultiplied);
        let mut pipelines = Pipelines {
            layout,
            quad,
            lcd: None,
            backdrop: None,
            format,
        };
        if lcd {
            pipelines.build_lcd(device);
        }
        pipelines
    }

    /// Requires `DUAL_SOURCE_BLENDING`.
    pub fn build_lcd(&mut self, device: &wgpu::Device) {
        if self.lcd.is_none() {
            self.lcd = Some(quad_pipeline(
                device,
                &self.layout,
                self.format,
                true,
                PER_CHANNEL_BLENDING,
            ));
        }
    }

    pub fn build_backdrop(&mut self, device: &wgpu::Device) {
        if self.backdrop.is_none() {
            self.backdrop = Some(quad_pipeline(
                device,
                &self.layout,
                self.format,
                false,
                BACKDROP_BLENDING,
            ));
        }
    }

    pub fn backdrop(&self) -> Option<&wgpu::RenderPipeline> {
        self.backdrop.as_ref()
    }

    pub fn lcd(&self) -> Option<&wgpu::RenderPipeline> {
        self.lcd.as_ref()
    }
}

pub(crate) struct ImagePipeline {
    pub pipeline: wgpu::RenderPipeline,
    /// The layout of its group 1: one picture's texture and its sampler.
    pub layout: wgpu::BindGroupLayout,
}

impl ImagePipeline {
    /// Shared group 0 keeps quad globals bound.
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> ImagePipeline {
        let globals = bind_group_layout(device);
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("ned.image.bind"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("ned.image.layout"),
            bind_group_layouts: &[Some(&globals), Some(&layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ned.image.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/image.wgsl").into()),
        });
        const ATTRIBUTES: [wgpu::VertexAttribute; 2] =
            wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4];
        let instances = wgpu::VertexBufferLayout {
            array_stride: size_of::<ImageInstance>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("ned.image"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[Some(instances)],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        ImagePipeline { pipeline, layout }
    }
}

/// The shader reads both atlases with `textureLoad`, so they need no sampler.
fn bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let texture = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2Array,
            multisampled: false,
        },
        count: None,
    };
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ned.quad.bind"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            texture(1),
            texture(2),
        ],
    })
}

fn quad_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
    dual_source: bool,
    blend: wgpu::BlendState,
) -> wgpu::RenderPipeline {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("ned.quad.layout"),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    let source = if dual_source {
        concat!(
            "enable dual_source_blending;\n",
            include_str!("shaders/quad.wgsl"),
            include_str!("shaders/quad_dual.wgsl")
        )
    } else {
        concat!(
            include_str!("shaders/quad.wgsl"),
            include_str!("shaders/quad_single.wgsl")
        )
    };
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("ned.quad.wgsl"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    const ATTRIBUTES: [wgpu::VertexAttribute; 4] =
        wgpu::vertex_attr_array![0 => Float32x4, 1 => Uint16x4, 2 => Uint32, 3 => Uint32];
    let instances = wgpu::VertexBufferLayout {
        array_stride: size_of::<Quad>() as wgpu::BufferAddress,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &ATTRIBUTES,
    };
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("ned.quad"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(instances)],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

/// The second fragment output supplies per-channel coverage for `src + dst * (1 - cover)`.
const PER_CHANNEL_BLENDING: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrc1,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrc1,
        operation: wgpu::BlendOperation::Add,
    },
};

/// The blend constant is the frame's clear alpha. Scaling only the source by it keeps
/// overlapping backgrounds at that alpha and lets a divider cover an opaque glyph
/// without leaving a darker patch. Text, cursors and cards keep their own opacity.
pub(crate) const BACKDROP_BLENDING: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Constant,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Constant,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
};
