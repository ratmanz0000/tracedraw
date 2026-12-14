use super::*;
use eframe::egui_wgpu::{Renderer, ScreenDescriptor};
use std::time::Instant;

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
    let screen = ScreenDescriptor {
        size_in_pixels: [t.width(), t.height()],
        pixels_per_point: 1.,
    };
    let rect = egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(t.width() as f32, t.height() as f32),
    );
    let mut mesh = egui::Mesh::with_texture(id);
    mesh.add_rect_with_uv(
        rect,
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
        egui::Color32::WHITE,
    );
    let jobs = [egui::ClippedPrimitive {
        clip_rect: rect,
        primitive: egui::epaint::Primitive::Mesh(mesh),
    }];
    let mut enc = d.create_command_encoder(&Default::default());
    let cmds = p.update_buffers(d, q, &mut enc, &jobs, &screen);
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
    p.render(&mut pass, &jobs, &screen);
    drop(pass);
    q.submit(cmds.into_iter().chain([enc.finish()]));
    d.poll(wgpu::PollType::wait_indefinitely()).unwrap();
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
    let Worker {
        targets,
        mut renderer,
        scene,
        ..
    } = Worker::new(d.clone(), q.clone(), 1379, 658, scene).unwrap();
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
    for c in [home, views[1], home] {
        let view = ViewTransform {
            zoom: c.zoom,
            origin_x: c.x,
            origin_y: c.y,
            stretch_y: 1.,
        };
        let start = Instant::now();
        loop {
            if let Some((id, actual)) = canvas.texture(&ctx, &doc, page, 1, 1379, 658, view) {
                if camera(actual) == c {
                    ids.push(id);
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
    assert!(expected == pixels(&d, &q, &output));
}
