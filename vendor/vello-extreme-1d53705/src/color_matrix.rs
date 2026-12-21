//! Ordered 4x5 straight-color transforms over premultiplied RGBA8 textures.
use crate::wgpu::{self, Device, Queue, Texture, TextureFormat, TextureUsages};
use wgpu::util::DeviceExt;

/// Row-major coefficients. The fifth column is a normalized channel bias.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorMatrix(pub [[f32; 5]; 4]);

impl ColorMatrix {
    pub const IDENTITY: Self = Self([
        [1., 0., 0., 0., 0.],
        [0., 1., 0., 0., 0.],
        [0., 0., 1., 0., 0.],
        [0., 0., 0., 1., 0.],
    ]);
    pub const INVERT: Self = Self([
        [-1., 0., 0., 0., 1.],
        [0., -1., 0., 0., 1.],
        [0., 0., -1., 0., 1.],
        [0., 0., 0., 1., 0.],
    ]);
    pub const DESATURATE: Self = Self([
        [0.299, 0.587, 0.114, 0., 0.],
        [0.299, 0.587, 0.114, 0., 0.],
        [0.299, 0.587, 0.114, 0., 0.],
        [0., 0., 0., 1., 0.],
    ]);
}

/// Reuse on one device. One texture read and write per pixel for up to
/// eight stages. Preserve the intermediate 8-bit clipping of bitmap FX.
pub struct MatrixPass(wgpu::RenderPipeline);

impl MatrixPass {
    pub const LIMIT: usize = 8;
    pub fn new(device: &Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Extreme ColorMatrix"),
            source: wgpu::ShaderSource::Wgsl(include_str!("color_matrix.wgsl").into()),
        });
        Self(
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Extreme ColorMatrix"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: TextureFormat::Rgba8Unorm,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            }),
        )
    }

    pub(crate) fn encode(chain: &[ColorMatrix]) -> Option<Vec<u8>> {
        if chain.is_empty() || chain.len() > Self::LIMIT {
            return None;
        }
        let size = 16 + 80 * Self::LIMIT;
        let mut bytes = Vec::with_capacity(size);
        bytes.extend_from_slice(&(chain.len() as u32).to_le_bytes());
        bytes.resize(16, 0);
        for ColorMatrix(rows) in chain {
            for column in 0..5 {
                for row in rows {
                    let v = *row.get(column)?;
                    if !v.is_finite() || v.abs() > f32::MAX / 8. {
                        return None;
                    }
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        bytes.resize(size, 0);
        Some(bytes)
    }

    /// Return a new sampled texture. The source is never modified.
    pub fn apply(
        &self,
        device: &Device,
        queue: &Queue,
        source: &Texture,
        chain: &[ColorMatrix],
    ) -> Option<Texture> {
        self.apply_encoded(device, queue, source, &Self::encode(chain)?)
    }

    pub(crate) fn apply_encoded(
        &self,
        device: &Device,
        queue: &Queue,
        source: &Texture,
        data: &[u8],
    ) -> Option<Texture> {
        if source.format() != TextureFormat::Rgba8Unorm
            || source.sample_count() != 1
            || source.dimension() != wgpu::TextureDimension::D2
            || source.depth_or_array_layers() != 1
            || !source.usage().contains(TextureUsages::TEXTURE_BINDING)
        {
            return None;
        }

        let params = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Matrix coefficients"),
            contents: data,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let output = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("ColorMatrix result"),
            size: source.size(),
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            mip_level_count: 1,
            sample_count: 1,
            view_formats: &[],
            usage: TextureUsages::RENDER_ATTACHMENT
                | TextureUsages::TEXTURE_BINDING
                | TextureUsages::COPY_SRC,
        });
        let input = source.create_view(&Default::default());
        let view = output.create_view(&Default::default());
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Matrix inputs"),
            layout: &self.0.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&input),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ColorMatrix"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.0);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        queue.submit([encoder.finish()]);
        Some(output)
    }
}

#[test]
fn reject_invalid_parameters_before_submission() {
    let mut m = ColorMatrix::IDENTITY;
    assert_eq!(MatrixPass::encode(&[m; 8]).unwrap().len(), 656);
    assert!(MatrixPass::encode(&[m; 9]).is_none());
    assert!(MatrixPass::encode(&[]).is_none());
    m.0[0][1] = f32::NAN;
    assert!(MatrixPass::encode(&[m]).is_none());
}
