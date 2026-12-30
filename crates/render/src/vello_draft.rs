//! Opt-in native draft path for a layer of long, simple open strokes.
//! Finish the complete transparent layer before touching the destination.
use super::*;
use std::sync::{Mutex, OnceLock};
use vello_extreme::{
    Camera, Lod, MapRenderer, Scene, Work,
    kurbo::{Affine as MapAffine, BezPath as MapPath, Cap, Join, Stroke as Outline},
    peniko::Color as Ink,
    wgpu,
};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
#[cfg(test)]
std::thread_local! { static BATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
// Store the exact input separately from the draft approximation. Neither a
// shape ID nor an allocator address proves that a retained image is current.
#[derive(Clone, Copy, PartialEq)]
struct Style {
    rgba: [u8; 4],
    width_px: f64,
    miter: f64,
    cap: Cap,
    join: Join,
}

struct Input<'a> {
    path: &'a BezPath,
    style: Style,
}

struct Road {
    original: BezPath,
    geometry: MapPath,
    bounds: Rect,
    style: Style,
    outline: Outline,
}

impl Road {
    fn new(input: &Input<'_>, zoom: f64) -> Option<Self> {
        let style = input.style;
        let width = style.width_px / zoom;
        if !width.is_finite() || width <= 0. {
            return None;
        }
        let mut path = MapPath::with_capacity(input.path.elements().len());
        for el in input.path.elements() {
            match *el {
                PathEl::MoveTo(p) => path.move_to((p.x, p.y)),
                PathEl::LineTo(p) => path.line_to((p.x, p.y)),
                PathEl::QuadTo(p, q) => path.quad_to((p.x, p.y), (q.x, q.y)),
                PathEl::CurveTo(p, q, t) => path.curve_to((p.x, p.y), (q.x, q.y), (t.x, t.y)),
                PathEl::ClosePath => return None,
            }
        }
        if !path.is_finite() {
            return None;
        }
        let geometry = if zoom <= 2. {
            Lod::roads(&path).path(zoom).clone()
        } else {
            path
        };
        Some(Self {
            original: input.path.clone(),
            geometry,
            bounds: input.path.control_box(),
            style,
            outline: Outline::new(width)
                .with_caps(style.cap)
                .with_join(style.join)
                .with_miter_limit(style.miter),
        })
    }

    fn draw(&self, scene: &mut Scene, w: u16, h: u16, view: Camera) {
        let b = self.bounds;
        let pad = self.style.width_px * self.style.miter.max(1.) + 2.;
        if b.x1 * view.zoom + view.x < -pad
            || b.x0 * view.zoom + view.x > f64::from(w) + pad
            || view.y - b.y0 * view.zoom < -pad
            || view.y - b.y1 * view.zoom > f64::from(h) + pad
        {
            return;
        }
        let [r, g, b, a] = self.style.rgba;
        scene.set_paint(Ink::from_rgba8(r, g, b, a));
        scene.set_stroke(self.outline.clone());
        scene.stroke_path(&self.geometry);
    }
}

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    frame: Option<Frame>,
}

struct Frame {
    renderer: MapRenderer,
    tex: wgpu::Texture,
    buf: wgpu::Buffer,
    roads: Vec<Road>,
    zoom: f64,
}

impl Gpu {
    fn new() -> Option<Self> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        desc.backends = match std::env::var("TRACEDRAW_EXTREME_BACKEND").as_deref() {
            Ok("gl") => wgpu::Backends::GL,
            Ok("vulkan") => wgpu::Backends::VULKAN,
            _ => wgpu::Backends::GL | wgpu::Backends::VULKAN,
        };
        let instance = wgpu::Instance::new(desc);
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).ok()?;
        if adapter.get_info().device_type == wgpu::DeviceType::Cpu {
            return None;
        }
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).ok()?;
        Some(Self {
            device,
            queue,
            frame: None,
        })
    }

    fn raster(
        &mut self,
        width: u32,
        height: u32,
        view: Camera,
        inputs: &[Input<'_>],
    ) -> Option<(Pixmap, Work)> {
        if self
            .frame
            .as_ref()
            .is_none_or(|f| f.tex.width() != width || f.tex.height() != height)
        {
            self.frame = None;
            self.frame = Some(Frame::new(&self.device, width, height)?);
        }
        let output = self
            .frame
            .as_mut()?
            .raster(&self.device, &self.queue, view, inputs);
        if output.is_none() {
            self.frame = None;
        }
        output
    }
}

impl Frame {
    fn new(device: &wgpu::Device, width: u32, height: u32) -> Option<Self> {
        if width.max(height) > device.limits().max_texture_dimension_2d {
            return None;
        }
        let stride = (width * 4).next_multiple_of(256);
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Draft strokes"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let renderer = MapRenderer::new(device, &tex).ok()?;
        Some(Self {
            renderer,
            tex,
            buf,
            roads: Vec::new(),
            zoom: 0.,
        })
    }

    fn raster(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: Camera,
        inputs: &[Input<'_>],
    ) -> Option<(Pixmap, Work)> {
        let same = self.zoom == view.zoom
            && self.roads.len() == inputs.len()
            && self
                .roads
                .iter()
                .zip(inputs)
                .all(|(a, b)| a.style == b.style && &a.original == b.path);
        if !same {
            self.renderer.invalidate();
            self.roads.clear();
            for item in inputs {
                self.roads.push(Road::new(item, view.zoom)?);
            }
            self.zoom = view.zoom;
        }
        let roads = &self.roads;
        let tex = &self.tex;
        let work = self
            .renderer
            .render(device, queue, tex, view, |scene, w, h, c| {
                // The map uses a Y-up world and the target uses a Y-down camera.
                scene.set_transform(MapAffine::new([c.zoom, 0., 0., -c.zoom, c.x, c.y]));
                for road in roads {
                    road.draw(scene, w, h, c);
                }
            })
            .ok()?;
        let (width, height) = (tex.width(), tex.height());
        let stride = (width * 4).next_multiple_of(256);
        let buf = &self.buf;
        let mut enc = device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            },
            tex.size(),
        );
        queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
        rx.try_recv().ok()?.ok()?;
        let mut out = Pixmap::new(width, height)?;
        let len = width as usize * 4;
        for (dst, src) in out.data_mut().chunks_exact_mut(len).zip(
            buf.slice(..)
                .get_mapped_range()
                .ok()?
                .chunks_exact(stride as usize),
        ) {
            dst.copy_from_slice(src.get(..len)?);
        }
        buf.unmap();
        Some((out, work))
    }
}

pub(super) fn enabled() -> bool {
    std::env::var_os("TRACEDRAW_VELLO_DRAFT").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(super) fn suitable(s: &Shape) -> bool {
    let ShapeKind::Path {
        path,
        closed: false,
    } = &s.kind
    else {
        return false;
    };
    s.transform == Affine::IDENTITY
        && path.elements().len() >= 1024
        && s.opacity.is_finite()
        && s.opacity <= 1.
        && !s.overprint_fill
        && s.stroke
            .as_ref()
            .is_some_and(|p| p.width.is_finite() && p.width > 0. && road_strokes::eligible(s, p))
}

fn batch<'a>(r: &Renderer<'_>, shapes: impl Iterator<Item = &'a Shape>) -> Option<Pixmap> {
    let (w, h) = (r.pixmap.width(), r.pixmap.height());
    let [zoom, b, c, d, x, y] = r.screen.as_coeffs();
    if b != 0.
        || c != 0.
        || d != -zoom
        || zoom != r.zoom
        || !zoom.is_finite()
        || zoom <= 0.
        || !x.is_finite()
        || !y.is_finite()
    {
        return None;
    }
    let view = Camera { zoom, x, y };
    let mut inputs = Vec::new();
    let mut any = false;
    // Bound the retained geometry on untrusted files. A failed batch leaves
    // the destination intact so the caller can use the ordinary renderer.
    let mut remaining = 1_000_000usize;
    for s in shapes.filter(|s| s.visible) {
        if !suitable(s) || is_cancelled(r.cancel) {
            return None;
        }
        let ShapeKind::Path { path, .. } = &s.kind else {
            return None;
        };
        remaining = remaining.checked_sub(path.elements().len())?;
        let stroke = s.stroke.as_ref()?;
        let (_, style) = r.stroke_paint(stroke, s.transform);
        let [red, green, blue] = stroke.color.to_rgb8();
        let join = match style.line_join {
            LineJoin::Miter => Join::Miter,
            LineJoin::Round => Join::Round,
            LineJoin::Bevel => Join::Bevel,
            _ => return None,
        };
        let cap = match style.line_cap {
            LineCap::Butt => Cap::Butt,
            LineCap::Round => Cap::Round,
            LineCap::Square => Cap::Square,
        };
        let width = if style.width == 0. {
            1.
        } else {
            style.width as f64
        };
        let margin = width * f64::from(style.miter_limit).max(1.) + 2.;
        let b = r.screen.transform_rect_bbox(path.control_box());
        if !b.is_finite()
            || !margin.is_finite()
            || !style.miter_limit.is_finite()
            || b.x0.abs().max(b.y0.abs()).max(b.x1.abs()).max(b.y1.abs()) > 1e6
        {
            return None;
        }
        any |= b.x1 >= -margin
            && b.y1 >= -margin
            && b.x0 <= f64::from(w) + margin
            && b.y0 <= f64::from(h) + margin;
        inputs.push(Input {
            path,
            style: Style {
                rgba: [red, green, blue, (s.opacity * 255.).round() as u8],
                width_px: width,
                miter: style.miter_limit.into(),
                cap,
                join,
            },
        });
    }
    if !any || is_cancelled(r.cancel) {
        return None;
    }
    static GPU: OnceLock<Mutex<Option<Gpu>>> = OnceLock::new();
    let mut guard = GPU.get_or_init(|| Mutex::new(Gpu::new())).lock().ok()?;
    if is_cancelled(r.cancel) {
        return None;
    }
    guard
        .as_mut()?
        .raster(w, h, view, &inputs)
        .map(|(layer, _)| layer)
}

pub(super) fn paint(r: &mut Renderer<'_>, shapes: &tracedraw_core::document::LayerShapes) -> bool {
    paint_run(r, shapes.iter())
}

/// The caller limits this slice to one uninterrupted run in paint order.
pub(super) fn paint_candidates(r: &mut Renderer<'_>, shapes: &[&Shape]) -> bool {
    paint_run(r, shapes.iter().copied())
}

fn paint_run<'a>(r: &mut Renderer<'_>, shapes: impl Iterator<Item = &'a Shape>) -> bool {
    if !r.flags.draft
        || r.flags.wireframe
        || !r.flags.anti_alias
        || r.flags.simulate_overprints
        || r.pixmap.width() > 4096
        || r.pixmap.height() > 4096
        || r.flags.atop
        || r.flags.text_outline
        || r.preview.is_some()
        || !enabled()
    {
        return false;
    }
    let Ok(Some(layer)) =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| batch(r, shapes)))
    else {
        return false;
    };
    if is_cancelled(r.cancel) {
        return false;
    }
    #[cfg(test)]
    BATCHES.with(|n| n.set(n.get() + 1));
    vello_extreme::composite_over(r.pixmap.data_mut(), layer.data())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "Requires TRACEDRAW_MAP_FIXTURE, TRACEDRAW_VELLO_DRAFT=1 and Vulkan"]
    fn real_map_layer_runs_through_renderer() {
        let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
        let mut doc = Document::from_tdraw_bytes(&bytes).unwrap();
        let page = &mut doc.pages[0];
        let id = page.id;
        for layer in &mut page.layers {
            layer.visible = layer.shapes.len() == 100 && layer.shapes.iter().all(suitable);
        }
        assert!(page.layers.iter().any(|l| l.visible));
        BATCHES.with(|n| n.set(0));
        let opts = RenderOptions {
            width: 1379,
            height: 658,
            draft: true,
            paper: false,
            anti_alias: true,
            view: ViewTransform {
                zoom: 1.4890636205673218,
                origin_x: -206.,
                origin_y: 1227.,
                stretch_y: 1.,
            },
            ..Default::default()
        };
        let pm = render_page_on_one_thread(&doc, id, &opts).unwrap();
        assert_eq!(BATCHES.with(|n| n.get()), 1);
        assert!(pm.pixels().iter().any(|p| (1..255).contains(&p.alpha())));
        assert!(pm.pixels().iter().any(|p| p.alpha() == 0));
        let mut moved = opts.clone();
        moved.view.origin_x += 53.;
        moved.view.origin_y += 37.;
        let before = BATCHES.with(|n| n.get());
        let parts = render_page_parts(&doc, id, &[moved, opts]).unwrap();
        assert_eq!(BATCHES.with(|n| n.get()), before + 2);
        assert_ne!(parts[0].data(), pm.data());
        assert!(parts[1].data().iter().zip(pm.data()).all(|(a,b)| a.abs_diff(*b) <= 1));
    }
    #[test]
    fn unsupported_strokes_use_normal_renderer() {
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        for i in 1..1100 {
            path.line_to((i as f64, 5.));
        }
        let mut s = Shape::new(
            ShapeId(1),
            ShapeKind::Path {
                path,
                closed: false,
            },
        );
        s.fill = Fill::None;
        s.stroke = Some(Stroke::new(Color::rgb8(20, 30, 40), 0.4));
        assert!(suitable(&s));
        s.fill = Fill::Solid(Color::rgb8(10, 10, 10));
        assert!(!suitable(&s));
        s.fill = Fill::None;
        s.transform = Affine::translate((1., 0.));
        assert!(!suitable(&s));
    }
    #[test]
    #[ignore = "Requires a hardware Vulkan adapter"]
    fn translucent_stroke_on_odd_width_surface() {
        let mut gpu = Gpu::new().unwrap();
        let mut line = BezPath::new();
        line.move_to((5., 12.));
        line.line_to((90., 12.));
        let mut style = Style {
            rgba: [255, 0, 0, 128],
            width_px: 4.,
            miter: 4.,
            cap: Cap::Butt,
            join: Join::Miter,
        };
        for (w, h) in [(127, 64), (257, 97)] {
            let view = Camera {
                zoom: 1.,
                x: 0.,
                y: 24.,
            };
            let (pm, work) = gpu
                .raster(w, h, view, &[Input { path: &line, style }])
                .unwrap();
            assert_eq!(work, Work::Full);
            assert_eq!((pm.width(), pm.height()), (w, h));
            assert_eq!(pm.pixel(35, 12).unwrap().alpha(), 128);
            assert_eq!(pm.pixel(35, 35).unwrap().alpha(), 0);
            let pan = Camera {
                x: 7.,
                y: 31.,
                ..view
            };
            let (moved, work) = gpu
                .raster(w, h, pan, &[Input { path: &line, style }])
                .unwrap();
            assert!(matches!(work, Work::Tiles { .. }));
            assert_eq!(moved.pixel(35, 19).unwrap().alpha(), 128);
            assert_eq!(moved.pixel(35, 12).unwrap().alpha(), 0);
            let (_, work) = gpu
                .raster(w, h, view, &[Input { path: &line, style }])
                .unwrap();
            assert_eq!(work, Work::Restored);
        }
        style.rgba = [0, 255, 0, 64];
        let view = Camera {
            zoom: 1.,
            x: 0.,
            y: 24.,
        };
        let (changed, work) = gpu
            .raster(257, 97, view, &[Input { path: &line, style }])
            .unwrap();
        assert_eq!(work, Work::Full);
        assert_eq!(changed.pixel(35, 12).unwrap().alpha(), 64);
        assert_eq!(changed.pixel(35, 12).unwrap().red(), 0);
        let mut replacement = BezPath::new();
        replacement.move_to((5., -11.));
        replacement.line_to((90., -11.));
        let (changed, work) = gpu
            .raster(
                257,
                97,
                view,
                &[Input {
                    path: &replacement,
                    style,
                }],
            )
            .unwrap();
        assert_eq!(work, Work::Full);
        assert_eq!(changed.pixel(35, 12).unwrap().alpha(), 0);
        assert_eq!(changed.pixel(35, 35).unwrap().alpha(), 64);
    }
}
