use super::*;
use eframe::egui_wgpu::{Renderer, ScreenDescriptor};
use std::time::Instant;

#[path = "../../../../tools/vello-extreme-bench/composite.rs"]
mod composite;

#[test]
#[ignore = "Hardware and TRACEDRAW_EXTREME_BACKEND required"]
fn fill_stroke_order() {
    use tracedraw_core::{Color, Fill, Rect, Shape, ShapeId, ShapeKind, Size, Stroke};
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    desc.backends = match std::env::var("TRACEDRAW_EXTREME_BACKEND").unwrap().as_str() {
        "gl" => wgpu::Backends::GL,
        "vulkan" => wgpu::Backends::VULKAN,
        _ => panic!(),
    };
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    let (d, q) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let mut doc = Document::new("pair", Size::new(64., 64.));
    let page = doc.pages[0].id;
    let mut square = Shape::new(
        ShapeId(100),
        ShapeKind::Rect {
            rect: Rect::new(16., 16., 48., 48.),
            radius: 0.,
            corners: None,
        },
    );
    square.fill = Fill::Solid(Color::rgb8(255, 0, 0));
    square.stroke = Some(Stroke::new(Color::rgb8(0, 0, 255), 8.));
    square.opacity = 0.5;
    doc.pages[0].layers[0].shapes.push(square);
    for behind in [false, true] {
        doc.pages[0].layers[0].shapes[0]
            .stroke
            .as_mut()
            .unwrap()
            .behind_fill = behind;
        let scene = MapScene::new(&doc, page).unwrap();
        assert!(scene.underlay().is_none());
        let (mut renderer, targets) = Viewport::new(&d, 64, 64).unwrap().into_parts();
        let c = Camera {
            zoom: 1.,
            x: 0.,
            y: 64.,
        };
        renderer
            .render(&d, &q, &targets[0], c, |s, w, h, c| scene.draw(s, w, h, c))
            .unwrap();
        let bytes = pixels(&d, &q, &targets[0]);
        let sample = |x: usize| &bytes[(32 * 64 + x) * 4..(32 * 64 + x + 1) * 4];
        let red = sample(32);
        let blue = sample(14);
        assert!(red[0] > red[2] && blue[2] > blue[0]);
        assert!(red[1].abs_diff(128) <= 1 && blue[1].abs_diff(128) <= 1);
        assert_eq!(sample(18), if behind { red } else { blue });

        // A retained bridge must keep the original translucent pixels even
        // when the renderer cycles back to the same output slot.
        if Viewport::DETACH_OUTPUT {
            let mut viewport = Viewport::new(&d, 64, 64).unwrap();
            let draw = |v: &mut Viewport, camera| {
                v.render(&d, &q, (64, 64), camera, |s, w, h, c| scene.draw(s, w, h, c)).unwrap()
            };
            let original = draw(&mut viewport, c);
            let frozen = pixels(&d, &q, &original.texture);
            assert!(viewport.detach_output(&d, &original.texture));
            assert!(!viewport.detach_output(&d, &original.texture));
            draw(&mut viewport, Camera { x: 7., ..c });
            let replaced = draw(&mut viewport, Camera { x: 17., ..c });
            assert_eq!(original.slot, replaced.slot);
            assert_ne!(original.texture, replaced.texture);
            assert_eq!(frozen, pixels(&d, &q, &original.texture));
            assert_ne!(frozen, pixels(&d, &q, &replaced.texture));
        }
    }
}

#[test]
#[ignore = "Hardware and TRACEDRAW_EXTREME_BACKEND required"]
fn color_matrix_pixels() {
    use tracedraw_render::extreme::{ColorMatrix, MatrixPass};
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    desc.backends = match std::env::var("TRACEDRAW_EXTREME_BACKEND").unwrap().as_str() {
        "gl" => wgpu::Backends::GL,
        "vulkan" => wgpu::Backends::VULKAN,
        _ => panic!(),
    };
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    eprintln!("matrix hardware {:?}", adapter.get_info());
    assert_ne!(adapter.get_info().device_type, wgpu::DeviceType::Cpu);
    let (d, q) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let size = wgpu::Extent3d {
        width: 3,
        height: 2,
        depth_or_array_layers: 1,
    };
    let src = d.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        sample_count: 1,
        mip_level_count: 1,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let original = [
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 0, 0, 0, 0, 64, 32, 0, 128, 230, 60, 90,
        255,
    ];
    q.write_texture(
        src.as_image_copy(),
        &original,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(12),
            rows_per_image: None,
        },
        size,
    );
    let pass = MatrixPass::new(&d);
    let run = |chain: &[ColorMatrix]| pixels(&d, &q, &pass.apply(&d, &q, &src, chain).unwrap());
    assert_eq!(run(&[ColorMatrix::IDENTITY]), original);
    assert_eq!(
        run(&[ColorMatrix::INVERT]),
        [
            0, 255, 255, 255, 255, 0, 255, 255, 255, 255, 0, 255, 0, 0, 0, 0, 64, 96, 128, 128, 25,
            195, 165, 255
        ]
    );
    assert_eq!(
        &run(&[ColorMatrix::DESATURATE])[..12],
        &[76, 76, 76, 255, 150, 150, 150, 255, 29, 29, 29, 255]
    );
    let mut mixer = ColorMatrix::IDENTITY;
    mixer.0[0] = [0., 0., 2., 0., 0.];
    let result = run(&[mixer, ColorMatrix::INVERT]);
    assert_eq!(&result[20..], &[75, 195, 165, 255]);
    assert_eq!(&result[8..12], &[0, 255, 0, 255]);
    let mut alpha = ColorMatrix::IDENTITY;
    alpha.0[3][3] = 0.5;
    assert_eq!(&run(&[alpha])[..4], &[128, 0, 0, 128]);
    assert_eq!(run(&[ColorMatrix::INVERT; 8]), original);

    // Exercise the desktop snapshot path. The saved result is already
    // inverted, so using it as the GPU source would invert twice.
    use tracedraw_core::{BitmapEffect, BitmapFxStack, Shape, ShapeId, ShapeKind, Size};
    let png = |red| {
        let color = if red == 40 {
            [red, 127, 128, 255]
        } else {
            [red, 128, 127, 255]
        };
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba(color));
        let mut bytes = std::io::Cursor::new(Vec::new());
        img.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        tracedraw_core::SharedBytes::from(bytes.into_inner())
    };
    let mut doc = Document::new("matrix", Size::new(2., 2.));
    let page = doc.pages[0].id;
    let rect = doc.pages[0].rect();
    let mut shape = Shape::new(
        ShapeId(102),
        ShapeKind::Bitmap {
            rect,
            width_px: 2,
            height_px: 2,
            png: png(215),
            fx: Some(Box::new(BitmapFxStack {
                rect,
                width_px: 2,
                height_px: 2,
                png: png(40),
                effects: vec![BitmapEffect {
                    id: "invert_colors".into(),
                    params: Default::default(),
                    visible: true,
                }],
            })),
        },
    );
    shape.stroke = None;
    doc.pages[0].layers[0].shapes.push(shape);
    let mut scene = MapScene::mixed_filters(&doc, page).unwrap();
    let mut lower = scene.take_underlay().unwrap();
    let base = BitmapBase::split_filters(&lower, page).unwrap();
    let mut cache = ImagePyramid::default();
    let first = resident_image(&base, &d, &q, 1., &mut cache).unwrap();
    assert_eq!(
        pixels(&d, &q, &first.texture),
        [215, 128, 127, 255].repeat(4)
    );
    base.set_cpu_bitmap(&mut lower, false).unwrap();
    assert!(!lower.pages[0].layers[0].visible);
    let second = resident_image(&base, &d, &q, 1.2, &mut cache).unwrap();
    assert_eq!(first.texture, second.texture);
    assert_eq!(cache.resident_levels(), 1);
}

#[test]
#[ignore = "Hardware and TRACEDRAW_EXTREME_BACKEND required"]
fn gaussian_halo() {
    use tracedraw_core::{Color, Fill, Rect, Shape, ShapeId, ShapeKind, Size};
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    desc.backends = match std::env::var("TRACEDRAW_EXTREME_BACKEND").unwrap().as_str() {
        "gl" => wgpu::Backends::GL,
        "vulkan" => wgpu::Backends::VULKAN,
        _ => panic!(),
    };
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    let (d, q) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let mut doc = Document::new("soft edge", Size::new(32., 32.));
    let page = doc.pages[0].id;
    let mut square = Shape::new(
        ShapeId(101),
        ShapeKind::Rect {
            rect: Rect::new(8., 8., 24., 24.),
            radius: 0.,
            corners: None,
        },
    );
    square.stroke = None;
    square.fill = Fill::Solid(Color::rgb8(255, 0, 0));
    square
        .effects
        .push(tracedraw_core::live::Effect::GaussianBlur {
            radius: 0.5,
            pins: Vec::new(),
        });
    doc.pages[0].layers[0].shapes.push(square);
    let scene = MapScene::mixed_filters(&doc, page).unwrap();
    let (mut renderer, targets) = Viewport::new(&d, 64, 64).unwrap().into_parts();
    let c = Camera {
        zoom: 2.,
        x: 0.,
        y: 64.,
    };
    renderer
        .render(&d, &q, &targets[0], c, |s, w, h, c| scene.draw(s, w, h, c))
        .unwrap();
    let bytes = pixels(&d, &q, &targets[0]);
    let alpha = |x: usize| bytes[(32 * 64 + x) * 4 + 3];
    let ramp: Vec<_> = (10..22).map(alpha).collect();
    eprintln!("halo,{ramp:?}");
    assert_eq!(alpha(5), 0);
    assert_eq!(alpha(32), 255);
    assert!(alpha(14) > 0 && alpha(15) < alpha(16) && alpha(16) < 255);
    assert!(ramp.windows(2).all(|pair| pair[0] <= pair[1]));

    let body = &mut doc.pages[0].layers[0].shapes[0];
    body.effects.clear();
    body.shadow = Some(tracedraw_core::Shadow {
        offset: tracedraw_core::geometry::Vec2::new(4., 0.),
        blur: 1.,
        ..Default::default()
    });
    let scene = MapScene::mixed_filters(&doc, page).unwrap();
    let (mut renderer, targets) = Viewport::new(&d, 64, 64).unwrap().into_parts();
    renderer
        .render(&d, &q, &targets[0], c, |s, w, h, c| scene.draw(s, w, h, c))
        .unwrap();
    let bytes = pixels(&d, &q, &targets[0]);
    let alpha = |x: usize| bytes[(32 * 64 + x) * 4 + 3];
    assert_eq!(alpha(15), 0);
    assert_eq!(alpha(16), 255);
    assert!(alpha(51).abs_diff(128) <= 1);
    assert!(alpha(55) > alpha(56) && alpha(56) > 0);
    assert_eq!(alpha(63), 0);
    renderer.compact_idle();
    let work = renderer
        .render(&d, &q, &targets[1], c, |s, w, h, c| scene.draw(s, w, h, c))
        .unwrap();
    assert_eq!(work, Work::Restored);
    assert_eq!(pixels(&d, &q, &targets[1]), bytes);
    renderer.invalidate();
    renderer
        .render(&d, &q, &targets[0], c, |s, w, h, c| scene.draw(s, w, h, c))
        .unwrap();
    assert_eq!(pixels(&d, &q, &targets[0]), bytes);
}

fn pixels(d: &wgpu::Device, q: &wgpu::Queue, t: &wgpu::Texture) -> Vec<u8> {
    let row = t.width() * 4;
    let stride = row.next_multiple_of(256);
    let b = d.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(stride) * u64::from(t.height()),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = d.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        t.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &b,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        t.size(),
    );
    q.submit([enc.finish()]);
    b.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
    d.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let data = b.slice(..).get_mapped_range().unwrap();
    let mut out = Vec::with_capacity((row * t.height()) as usize);
    for line in data.chunks_exact(stride as usize) {
        out.extend_from_slice(&line[..row as usize]);
    }
    out
}

fn present(d: &wgpu::Device, q: &wgpu::Queue, p: &mut Renderer, id: TextureId, t: &wgpu::Texture) {
    present_layers(d, q, p, &[(id, None)], t)
}

fn present_layers(
    d: &wgpu::Device,
    q: &wgpu::Queue,
    p: &mut Renderer,
    layers: &[(TextureId, Option<egui::Rect>)],
    t: &wgpu::Texture,
) {
    let screen = ScreenDescriptor {
        size_in_pixels: [t.width(), t.height()],
        pixels_per_point: 1.,
    };
    let rect = egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(t.width() as f32, t.height() as f32),
    );
    let jobs: Vec<_> = layers
        .iter()
        .map(|&(id, area)| {
            let mut mesh = egui::Mesh::with_texture(id);
            mesh.add_rect_with_uv(
                area.unwrap_or(rect),
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                egui::Color32::WHITE,
            );
            egui::ClippedPrimitive {
                clip_rect: rect,
                primitive: egui::epaint::Primitive::Mesh(mesh),
            }
        })
        .collect();
    present_jobs(d, q, p, t, &jobs, &screen)
}

fn present_jobs(
    d: &wgpu::Device,
    q: &wgpu::Queue,
    p: &mut Renderer,
    t: &wgpu::Texture,
    jobs: &[egui::ClippedPrimitive],
    screen: &ScreenDescriptor,
) {
    let mut enc = d.create_command_encoder(&Default::default());
    let cmds = p.update_buffers(d, q, &mut enc, jobs, screen);
    let view = t.create_view(&Default::default());
    let mut pass = enc
        .begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        })
        .forget_lifetime();
    p.render(&mut pass, jobs, screen);
    drop(pass);
    q.submit(cmds.into_iter().chain([enc.finish()]));
    d.poll(wgpu::PollType::wait_indefinitely()).unwrap();
}

#[test]
#[ignore = "Requires a wgpu adapter"]
fn zoom_preview_keeps_premultiplied_edges_and_clipped_coordinates() {
    let instance = wgpu::Instance::new(
        wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
    );
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    let (d, q) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let make = |width, usage| d.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width, height: 2, depth_or_array_layers: 1 },
        dimension: wgpu::TextureDimension::D2,
        mip_level_count: 1,
        sample_count: 1,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage,
        view_formats: &[],
    });
    let source = make(2, wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST);
    let output = make(4, wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC);
    q.write_texture(
        source.as_image_copy(),
        &[128, 64, 0, 128, 0, 0, 0, 0].repeat(2),
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(8), rows_per_image: None },
        source.size(),
    );
    let screen = ScreenDescriptor { size_in_pixels: [4, 2], pixels_per_point: 1. };
    let mut painter = Renderer::new(&d, output.format(), Default::default());
    let filter = zoom::Filter::new(&d, output.format());
    let view = source.create_view(&Default::default());
    let mut render = |left| {
        let at = egui::Rect::from_min_size(egui::pos2(left, 0.), egui::vec2(4., 4.));
        let callback = filter.callback(&d, &view, at, 1.);
        let jobs = [egui::ClippedPrimitive {
            clip_rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(4., 2.)),
            primitive: egui::epaint::Primitive::Callback(callback),
        }];
        present_jobs(&d, &q, &mut painter, &output, &jobs, &screen);
        pixels(&d, &q, &output)
    };
    let whole = render(0.);
    // A linear sample at 1/4 and 3/4 would give 96 and 32, nearest 128 and 0.
    for (pixel, expected) in whole.chunks_exact(4).zip([128, 103, 25, 0].into_iter().cycle()) {
        assert!(pixel[3].abs_diff(expected) <= 1);
        assert_eq!(pixel[0], pixel[3]);
        assert!((2 * i32::from(pixel[1]) - i32::from(pixel[3])).abs() <= 2);
        assert_eq!(pixel[2], 0);
    }
    let clipped = render(-1.);
    assert_eq!(&clipped[..12], &whole[4..16]);
    assert_eq!(&clipped[12..16], &[0; 4]);
}

#[test]
#[ignore = "Hardware, TRACEDRAW_MAP_FIXTURE and TRACEDRAW_EXTREME_BACKEND required"]
fn map_presentation() {
    tracedraw_text::install();
    let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
    let doc = Document::from_tdraw_bytes(&bytes).unwrap();
    drop(bytes);
    let doc = Arc::new(doc);
    let page = doc.pages[0].id;
    let scene = MapScene::new(&doc, page).unwrap();
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    desc.backends = match std::env::var("TRACEDRAW_EXTREME_BACKEND").unwrap().as_str() {
        "gl" => wgpu::Backends::GL,
        "vulkan" => wgpu::Backends::VULKAN,
        _ => panic!(),
    };
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    eprintln!("hardware {:?}", adapter.get_info());
    assert_ne!(adapter.get_info().device_type, wgpu::DeviceType::Cpu);
    let (d, q) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let (mut renderer, targets) = Viewport::new(&d, 1379, 658).unwrap().into_parts();
    let create = || {
        d.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: targets[0].size(),
            dimension: wgpu::TextureDimension::D2,
            mip_level_count: 1,
            sample_count: 1,
            format: targets[0].format(),
            usage: targets[0].usage(),
            view_formats: &[],
        })
    };
    let upload = create();
    let output = create();
    let mut painter = Renderer::new(&d, output.format(), Default::default());
    let ids = [&targets[0], &targets[1], &upload].map(|t| {
        painter.register_native_texture(
            &d,
            &t.create_view(&Default::default()),
            wgpu::FilterMode::Linear,
        )
    });
    let home = Camera {
        zoom: 1.4890636205673218,
        x: -206.,
        y: 1227.,
    };
    let pan = |x, y| Camera {
        x: home.x + x,
        y: home.y + y,
        ..home
    };
    let mut views = vec![home, pan(53., 0.), pan(53., 37.)];
    for i in 2..=11 {
        views.push(pan(53. * i as f64, 37. * i as f64));
    }
    views.extend([
        views[2],
        home,
        pan(0.5, 0.25),
        pan(53.5, 37.25),
        Camera {
            zoom: 1.4899176359176636,
            ..home
        },
        home,
    ]);
    let draw = |s: &mut _, w, h, c| scene.draw(s, w, h, c);
    for rep in 0..=10 {
        for (i, &c) in views.iter().enumerate() {
            let slot = i % 2;
            let t = &targets[slot];
            let mut reference = None;
            for direct in [rep % 2 == 0, rep % 2 != 0] {
                let start = Instant::now();
                let work = renderer.render(&d, &q, t, c, draw).unwrap();
                if rep > 0 {
                    assert!(matches!(
                        work,
                        Work::Restored | Work::Tiles { misses: 0, .. }
                    ));
                }
                let id = if direct {
                    ids[slot]
                } else {
                    let bytes = pixels(&d, &q, t);
                    q.write_texture(
                        upload.as_image_copy(),
                        &bytes,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(t.width() * 4),
                            rows_per_image: None,
                        },
                        t.size(),
                    );
                    ids[2]
                };
                present(&d, &q, &mut painter, id, &output);
                let us = start.elapsed().as_micros();
                eprintln!("sample,{rep},{i},{direct},{us},{work:?}");
                if rep == 0 {
                    let rgba = pixels(&d, &q, &output);
                    assert!(rgba.chunks_exact(4).any(|p| p[3] > 0));
                    if let Some(previous) = reference.take() {
                        assert!(rgba == previous, "frame {i} differs");
                    } else {
                        reference = Some(rgba);
                    }
                }
            }
        }
    }
    drop(renderer);
    drop(scene);
    let expected = pixels(&d, &q, &output);
    let ctx = Context::default();
    let state = RenderState {
        instance,
        available_adapters: vec![adapter.clone()],
        adapter,
        device: d.clone(),
        queue: q.clone(),
        target_format: output.format(),
        renderer: Arc::new(egui::epaint::mutex::RwLock::new(painter)),
        surface_config: eframe::egui_wgpu::SurfaceConfig::LOW_LATENCY,
    };
    install(&ctx, &state);
    let mut canvas = Canvas::default();
    let mut ids = Vec::new();
    let mut bases = Vec::new();
    let labels = std::sync::Arc::new(std::sync::Mutex::new(LabelCache::default()));
    for c in [home, views[1], home, Camera { zoom: 0.7, ..home }, home] {
        let view = ViewTransform {
            zoom: c.zoom,
            origin_x: c.x,
            origin_y: c.y,
            stretch_y: 1.,
        };
        let start = Instant::now();
        loop {
            if let Some((id, actual)) = canvas.texture(&ctx, &doc, page, 1, 1379, 658, view, labels.clone(), None) {
                if camera(actual) == c {
                    ids.push(id);
                    if d.limits().max_texture_dimension_2d >= 3000 {
                        let (base, _) = canvas.0.as_ref().unwrap().bitmap.as_ref().unwrap();
                        bases.push(base.texture.clone());
                        assert!(!canvas.underlay().unwrap().pages[0].layers[0].visible);
                    }
                    present(&d, &q, &mut state.renderer.write(), id, &output);
                    break;
                }
            }
            assert!(start.elapsed() < Duration::from_secs(90));
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(canvas.underlay().is_some());
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids[0], ids[2]);
    if !bases.is_empty() {
        assert_eq!(bases[0], bases[1]);
        assert_eq!(bases[0], bases[2]);
        assert_ne!(bases[2], bases[3]);
        assert_eq!(bases[0], bases[4]);
    }
    assert!(expected == pixels(&d, &q, &output));
    if let Some(session) = canvas.0.as_mut() {
        if let Some((resident, id)) = session.bitmap.clone() {
            session.window = Some(doc.clone());
            session.set_base(None, session.underlay.clone());
            if session.overview.as_ref().is_some_and(|(r, _)| r.texture == resident.texture) {
                session.window = None;
                session.set_base(Some(resident), session.underlay.clone());
                assert_eq!(session.bitmap.as_ref().map(|(_, key)| *key), Some(id));
                assert!(session.overview.is_none());
            }
        }
    }
}
