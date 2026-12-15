//! Reconstruct only an enlarged, temporary vector front. The final image
//! and same-scale pans keep egui's normal texture path.
use eframe::{egui_wgpu, wgpu};
use egui::epaint::{PaintCallback, PaintCallbackInfo};
use wgpu::util::DeviceExt;

const SHADER: &str = r#"
@group(0) @binding(0) var front: texture_2d<f32>;
@group(0) @binding(1) var linear_filter: sampler;
@group(0) @binding(2) var<uniform> placement: vec4<f32>;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = array<vec2<f32>, 3>(vec2(-1., -1.), vec2(3., -1.), vec2(-1., 3.));
    return vec4(p[i], 0., 1.);
}

@fragment
fn fs(@builtin(position) pixel: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = (pixel.xy - placement.xy) * placement.zw;
    let size = vec2<f32>(textureDimensions(front));
    let coord = uv * size - vec2(0.5);
    let f = fract(coord);
    // Blend linear and cubic Hermite weights. This narrows soft edges
    // without nearest-neighbor steps, negative lobes or alpha overshoot.
    let weight = mix(f, f * f * (vec2(3.0) - 2.0 * f), 0.6);
    return textureSampleLevel(front, linear_filter, (floor(coord) + weight + vec2(0.5)) / size, 0.);
}
"#;

pub(super) struct Filter {
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
}

impl Filter {
    pub(super) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Temporary vector zoom"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Temporary vector zoom"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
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
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self { pipeline, sampler }
    }

    pub(super) fn callback(
        &self,
        device: &wgpu::Device,
        texture: &wgpu::TextureView,
        at: egui::Rect,
        ppp: f32,
    ) -> PaintCallback {
        // egui clips the callback viewport at the window edges. Derive UVs
        // from the original projection, including fractional device offsets.
        let data = [
            at.left() * ppp,
            at.top() * ppp,
            (at.width() * ppp).recip(),
            (at.height() * ppp).recip(),
        ].map(f32::to_le_bytes);
        let placement = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Zoom placement"),
            contents: data.as_flattened(),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Zoom front"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(texture),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: placement.as_entire_binding(),
                },
            ],
        });
        egui_wgpu::Callback::new_paint_callback(at, Zoom {
            pipeline: self.pipeline.clone(),
            group,
        })
    }
}

struct Zoom {
    pipeline: wgpu::RenderPipeline,
    group: wgpu::BindGroup,
}

impl egui_wgpu::CallbackTrait for Zoom {
    fn paint(
        &self,
        _: PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        _: &egui_wgpu::CallbackResources,
    ) {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.group, &[]);
        pass.draw(0..3, 0..1);
    }
}
