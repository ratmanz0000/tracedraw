//! Experimental compute expansion for open solid paths with butt caps and
//! miter joins (limit 4). Call during geometry preparation on a native device
//! with compute support. Readback blocks. Keep original paint order and use
//! a nonzero fill for each returned outline. Fall back to the original stroke
//! on None, a device error, a change of style, or zoom beyond the chosen limit.
//! The subdivision tolerance bounds centerline interpolation only.

use crate::wgpu::{self as gpu, util::DeviceExt};
use crate::{
    Cmd,
    kurbo::{BezPath, PathEl, Point},
};

const IN: usize = 32;
const OUT: usize = 96;

fn eligible(cmd: &Cmd) -> bool {
    let Some((PathEl::MoveTo(_), rest)) = cmd.path().elements().split_first() else {
        return false;
    };
    cmd.stroke_width() > 0.
        && !rest.is_empty()
        && rest.iter().all(|e| {
            matches!(
                e,
                PathEl::LineTo(_) | PathEl::CurveTo(_, _, _) | PathEl::QuadTo(_, _)
            )
        })
}

fn encode(cmd: &Cmd, zoom: f64, bytes: &mut Vec<u8>, origins: &mut Vec<Point>) -> bool {
    let Some((&PathEl::MoveTo(mut p), rest)) = cmd.path().elements().split_first() else {
        return false;
    };
    for (i, &el) in rest.iter().enumerate() {
        let (a, b, q) = match el {
            PathEl::LineTo(q) => (p.lerp(q, 1. / 3.), p.lerp(q, 2. / 3.), q),
            PathEl::QuadTo(a, q) => (p.lerp(a, 2. / 3.), q.lerp(a, 2. / 3.), q),
            PathEl::CurveTo(a, b, q) => (a, b, q),
            _ => return false,
        };
        let (a, b, c) = (a - p, b - p, q - p);
        let radius = cmd.stroke_width() * 0.5;
        let scale = if i + 1 == rest.len() { -zoom } else { zoom };
        for f in [a.x, a.y, b.x, b.y, c.x, c.y, radius, scale] {
            if !f.is_finite()
                || f.abs() > 1e12
                || (f64::from(f as f32) - f).abs() * zoom > 1. / 4096.
            {
                return false;
            }
            bytes.extend_from_slice(&(f as f32).to_le_bytes());
        }
        origins.push(p);
        p = q;
    }
    true
}

fn decode(bytes: &[u8], origins: &[Point]) -> Option<BezPath> {
    if bytes.len() != origins.len().checked_mul(OUT)? || origins.is_empty() {
        return None;
    }
    let mut outline = BezPath::with_capacity(2 * origins.len() + 3);
    let mut reverse = Vec::with_capacity(origins.len() + 1);
    for (i, (row, &origin)) in bytes.chunks_exact(OUT).zip(origins).enumerate() {
        let count = u32::from_le_bytes(row.get(80..84)?.try_into().ok()?) as usize;
        let cap = usize::from(i + 1 == origins.len());
        if !(1 + cap..=4 + cap).contains(&count) {
            return None;
        }
        for pair in row.chunks_exact(16).take(count) {
            let read = |offset| {
                Some(f64::from(f32::from_le_bytes(
                    pair.get(offset..offset + 4)?.try_into().ok()?,
                )))
            };
            let left = Point::new(origin.x + read(0)?, origin.y + read(4)?);
            let right = Point::new(origin.x + read(8)?, origin.y + read(12)?);
            if !left.is_finite() || !right.is_finite() {
                return None;
            }
            if reverse.is_empty() {
                outline.move_to(left)
            } else {
                outline.line_to(left)
            }
            reverse.push(right);
        }
    }
    for p in reverse.into_iter().rev() {
        outline.line_to(p);
    }
    outline.close_path();
    Some(outline)
}

/// Precompute GPU-expanded outlines in command order, once per geometry level.
/// Unsupported geometry remains None. The supplied device must support compute
/// shaders and two storage buffers in a compute stage.
pub fn expand(
    d: &gpu::Device,
    q: &gpu::Queue,
    cmds: &[Cmd],
    zoom: f64,
) -> Result<Vec<Option<BezPath>>, &'static str> {
    if !zoom.is_finite() || !(1e-6..=1e6).contains(&zoom) {
        return Err("invalid zoom");
    }
    let limits = d.limits();
    if limits.max_compute_invocations_per_workgroup < 64
        || limits.max_compute_workgroup_size_x < 64
        || limits.max_storage_buffers_per_shader_stage < 2
    {
        return Err("compute unavailable");
    }
    let cap = (limits.max_storage_buffer_binding_size as usize / OUT)
        .min(limits.max_compute_workgroups_per_dimension as usize * 64)
        .min(65536);
    if cap == 0 {
        return Err("storage unavailable");
    }
    let shader = d.create_shader_module(gpu::ShaderModuleDescriptor {
        label: Some("Adaptive stroke expansion"),
        source: gpu::ShaderSource::Wgsl(include_str!("gpu_stroke.wgsl").into()),
    });
    let pipeline = d.create_compute_pipeline(&gpu::ComputePipelineDescriptor {
        label: Some("Adaptive stroke expansion"),
        layout: None,
        module: &shader,
        entry_point: Some("expand"),
        compilation_options: Default::default(),
        cache: None,
    });
    let mut results = vec![None; cmds.len()];
    let mut bytes = Vec::new();
    let mut origins = Vec::new();
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while cursor < cmds.len() {
        bytes.clear();
        origins.clear();
        ranges.clear();
        while let Some(cmd) = cmds.get(cursor) {
            let len = cmd.path().elements().len().saturating_sub(1);
            if len > cap || !eligible(cmd) {
                cursor += 1;
                continue;
            }
            let from = origins.len();
            if from + len > cap {
                break;
            }
            if encode(cmd, zoom, &mut bytes, &mut origins) {
                ranges.push((cursor, from..origins.len()));
            } else {
                bytes.truncate(from * IN);
                origins.truncate(from);
            }
            cursor += 1;
        }
        if origins.is_empty() {
            continue;
        }
        let size = (OUT * origins.len()) as u64;
        let input = d.create_buffer_init(&gpu::util::BufferInitDescriptor {
            label: Some("Stroke segments"),
            contents: &bytes,
            usage: gpu::BufferUsages::STORAGE,
        });
        let output = d.create_buffer(&gpu::BufferDescriptor {
            label: Some("Stroke vertices"),
            size,
            usage: gpu::BufferUsages::STORAGE | gpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let staging = d.create_buffer(&gpu::BufferDescriptor {
            label: Some("Stroke readback"),
            size,
            usage: gpu::BufferUsages::MAP_READ | gpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let group = d.create_bind_group(&gpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                gpu::BindGroupEntry {
                    binding: 0,
                    resource: input.as_entire_binding(),
                },
                gpu::BindGroupEntry {
                    binding: 1,
                    resource: output.as_entire_binding(),
                },
            ],
        });
        let mut encoder = d.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(origins.len().div_ceil(64) as u32, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&output, 0, &staging, 0, size);
        q.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        staging.slice(..).map_async(gpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        d.poll(gpu::PollType::wait_indefinitely())
            .map_err(|_| "device poll failed")?;
        rx.recv()
            .map_err(|_| "readback interrupted")?
            .map_err(|_| "stroke readback failed")?;
        {
            let mapped = staging.slice(..).get_mapped_range();
            #[cfg(feature = "wgpu30")]
            let mapped = mapped.map_err(|_| "stroke readback range invalid")?;
            for (i, range) in ranges.drain(..) {
                if let (Some(dst), Some(rows), Some(points)) = (
                    results.get_mut(i),
                    mapped.get(range.start * OUT..range.end * OUT),
                    origins.get(range),
                ) {
                    *dst = decode(rows, points);
                }
            }
        }
        staging.unmap();
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn segment_layout_and_failed_rows() {
        let mut path = BezPath::new();
        path.move_to((1., 2.));
        path.line_to((2., 2.));
        path.quad_to((2., 3.), (4., 5.));
        let cmd = Cmd::new(path.clone(), 1.).unwrap();
        assert!(eligible(&cmd));
        let mut bytes = Vec::new();
        let mut origins = Vec::new();
        assert!(encode(&cmd, 1.5, &mut bytes, &mut origins));
        assert_eq!(bytes.len(), IN * 2);
        assert_eq!(&bytes[60..], &(-1.5f32).to_le_bytes());
        assert!(decode(&[0; 2 * OUT], &origins).is_none());
        path.close_path();
        assert!(!eligible(&Cmd::new(path, 1.).unwrap()));
    }

    fn check_expansion(backend: gpu::Backend) {
        let mut desc = gpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = backend.into();
        let instance = gpu::Instance::new(desc);
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        assert_eq!(adapter.get_info().backend, backend);
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let line = || {
            let mut p = BezPath::new();
            p.move_to((1_000_000., 2.));
            p.line_to((1_000_006., 2.));
            p
        };
        let mut closed = line();
        closed.close_path();
        let mut curve = BezPath::new();
        curve.move_to((0., 0.));
        curve.curve_to((2., 0.1), (4., 0.1), (6., 0.));
        let mut reversal = line();
        reversal.line_to((1_000_000., 2.));
        let mut degenerate = line();
        degenerate.line_to((1_000_006., 2.));
        let mut steep = BezPath::new();
        steep.move_to((0., 0.));
        steep.curve_to((2., 10.), (4., 10.), (6., 0.));
        let mut cmds = vec![
            Cmd::new(line(), 0.5).unwrap(),
            Cmd::new(curve, 0.2).unwrap(),
            Cmd::new(closed, 0.5).unwrap(),
            Cmd::new(reversal, 0.5).unwrap(),
            Cmd::new(degenerate, 0.5).unwrap(),
            Cmd::new(steep, 0.5).unwrap(),
            Cmd::new(line(), 0.).unwrap(),
        ];
        // Exercise a partial workgroup and the boundary between adjacent paths.
        cmds.extend((0..64).map(|_| Cmd::new(line(), 0.5).unwrap()));
        assert!(expand(&device, &queue, &cmds, 0.).is_err());
        assert!(expand(&device, &queue, &cmds, f64::NAN).is_err());
        let result = expand(&device, &queue, &cmds, 1.5).unwrap();
        assert_eq!(result.len(), cmds.len());
        let rectangle = result[0].as_ref().unwrap();
        assert_eq!(rectangle.elements().len(), 5);
        let bbox = rectangle.control_box();
        for (value, expected) in [
            (bbox.x0, 1_000_000.),
            (bbox.x1, 1_000_006.),
            (bbox.y0, 1.75),
            (bbox.y1, 2.25),
        ] {
            assert!((value - expected).abs() < 1e-5);
        }
        // ceil(sqrt(48 * 1.5 * 0.1)) == 3 segments, four pairs and a close.
        let outline = result[1].as_ref().unwrap();
        assert!(outline.is_finite());
        assert_eq!(outline.elements().len(), 9);
        assert!(result[2..7].iter().all(Option::is_none));
        assert!(result[7..].iter().all(|p| p.as_ref() == Some(rectangle)));
    }

    #[test]
    #[ignore = "Requires OpenGL compute"]
    fn opengl_stroke_expansion() {
        check_expansion(gpu::Backend::Gl);
    }

    #[test]
    #[ignore = "Requires Vulkan compute"]
    fn vulkan_stroke_expansion() {
        check_expansion(gpu::Backend::Vulkan);
    }
}
