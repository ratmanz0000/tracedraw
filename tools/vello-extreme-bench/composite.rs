//! Paired, synchronous map composition benchmark. No window or swapchain.
use super::*;
use tracedraw_render::{render_page, RenderOptions};

const W: u32 = 1379;
const H: u32 = 658;

/// Isolate coverage differences from effects, text and texture sampling.
#[test]
#[ignore = "Requires the 160k map and hardware"]
fn map_coverage() {
    use std::collections::HashSet;
    let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
    let mut doc = Document::from_tdraw_bytes(&bytes).unwrap();
    drop(bytes);
    let page = doc.pages[0].id;
    doc.pages[0].layers.truncate(2);
    let scene = MapScene::mixed(&doc, page).unwrap();
    let reduced = scene.reduced_underlay(&doc, page).unwrap();
    let retained: HashSet<_> = reduced.pages[0].layers[1]
        .shapes
        .iter()
        .map(|s| s.id)
        .collect();
    let shapes: Vec<_> = doc.pages[0].layers[1]
        .shapes
        .iter()
        .filter(|s| !retained.contains(&s.id))
        .cloned()
        .collect();
    drop(reduced);
    drop(scene);
    drop(doc);
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    desc.backends = match std::env::var("TRACEDRAW_EXTREME_BACKEND").unwrap().as_str() {
        "gl" => wgpu::Backends::GL,
        "vulkan" => wgpu::Backends::VULKAN,
        _ => panic!(),
    };
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    let (d, q) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let c = Camera {
        zoom: 1.4890636205673218,
        x: -206.,
        y: 1227.,
    };
    for group in [
        "fills",
        "rect",
        "ellipse",
        "ellipse-2",
        "ellipse-4",
        "polygon",
        "paired",
        "paired-without-stroke",
    ] {
        use tracedraw_core::ShapeKind;
        let paired = group.starts_with("paired");
        let mut doc = Document::new("coverage", tracedraw_core::Size::new(1200., 1200.));
        let page = doc.pages[0].id;
        let layer = &mut doc.pages[0].layers[0];
        for s in &shapes {
            if s.stroke.is_some() != paired
                || !match group {
                    "rect" => matches!(s.kind, ShapeKind::Rect { .. }),
                    "ellipse" | "ellipse-2" | "ellipse-4" => {
                        matches!(s.kind, ShapeKind::Ellipse { .. })
                    }
                    "polygon" => matches!(s.kind, ShapeKind::Polygon { .. }),
                    _ => true,
                }
            {
                continue;
            }
            let mut item = s.clone();
            if group == "paired-without-stroke" {
                item.stroke = None;
            }
            layer.shapes.push(item);
        }
        let count = layer.shapes.len();
        assert!(count > 0);
        // Pairs close to the document boundary may be outside the home view.
        let c = if paired {
            let center = layer.shapes[count / 2].bounds().center();
            Camera {
                x: (W as f64 / 2. - center.x * c.zoom).round(),
                y: (H as f64 / 2. + center.y * c.zoom).round(),
                ..c
            }
        } else {
            c
        };
        let mut gpu = doc.clone();
        if group == "ellipse" || group == "ellipse-2" {
            use tracedraw_core::geometry::{BezPath, CubicBez, ParamCurve, PathEl, Point};
            let n = if group == "ellipse-2" { 2 } else { 1 };
            for s in &mut gpu.pages[0].layers[0].shapes {
                let mut out = BezPath::new();
                let mut from = Point::ZERO;
                for el in s.local_path().elements() {
                    match *el {
                        PathEl::CurveTo(b, c, d) => {
                            let curve = CubicBez::new(from, b, c, d);
                            for i in 0..n {
                                let sub = curve
                                    .subsegment(i as f64 / n as f64..(i + 1) as f64 / n as f64);
                                out.curve_to(sub.p1, sub.p2, sub.p3);
                            }
                            from = d;
                        }
                        PathEl::MoveTo(p) => {
                            out.move_to(p);
                            from = p;
                        }
                        PathEl::ClosePath => out.close_path(),
                        _ => panic!("unexpected ellipse segment"),
                    }
                }
                s.kind = ShapeKind::Path {
                    path: out,
                    closed: true,
                };
            }
        }
        let scene = MapScene::new(&gpu, page).unwrap();
        let Worker {
            targets,
            mut renderer,
            scene,
            ..
        } = Worker::new(d.clone(), q.clone(), W, H, scene).unwrap();
        renderer
            .render(&d, &q, &targets[0], c, |s, w, h, c| scene.draw(s, w, h, c))
            .unwrap();
        let rgba = pixels(&d, &q, &targets[0]);
        let opts = RenderOptions {
            width: W,
            height: H,
            view: ViewTransform {
                zoom: c.zoom,
                origin_x: c.x,
                origin_y: c.y,
                stretch_y: 1.,
            },
            draft: true,
            paper: true,
            ..Default::default()
        };
        let cpu = render_page(&doc, page, &opts).unwrap();
        let mut peak = 0;
        let mut changed = 0;
        let mut total = 0u64;
        let mut painted = 0usize;
        for (a, b) in rgba.chunks_exact(4).zip(cpu.data().chunks_exact(4)) {
            painted += usize::from(b[3] == 255 && b[..3] != [255, 255, 255]);
            let mut delta = 0;
            for j in 0..3 {
                let diff = a[j].abs_diff(b[j]);
                delta = delta.max(diff);
                total += u64::from(diff);
            }
            peak = peak.max(delta);
            changed += usize::from(delta > 3);
        }
        eprintln!("coverage,{group},{count},{peak},{changed},{total},{painted}");
        assert!(painted > 0);
    }
}

#[test]
#[ignore = "Real hardware and TRACEDRAW_MAP_FIXTURE required"]
fn map_composite() {
    let start = Instant::now();
    tracedraw_text::install();
    let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
    let doc = Document::from_tdraw_bytes(&bytes).unwrap();
    drop(bytes);
    let page = doc.pages[0].id;
    eprintln!("phase,load,{}", start.elapsed().as_micros());
    let start = Instant::now();
    let mixed = std::env::var_os("EXTREME_MIXED").is_some();
    let mut scene = if mixed && std::env::var_os("TRACEDRAW_EXTREME_FILTERS").is_some() {
        MapScene::mixed_filters(&doc, page)
    } else if mixed && std::env::var_os("TRACEDRAW_EXTREME_SHADOWS").is_some() {
        MapScene::mixed_shadows(&doc, page)
    } else if mixed {
        MapScene::mixed(&doc, page)
    } else {
        MapScene::new(&doc, page)
    }
    .unwrap();
    drop(doc);
    let lower = scene.take_underlay().unwrap();
    let base = BitmapBase::split(&lower, page).expect("fixture needs an opaque full-page base");
    let mut overlay = lower.clone();
    base.set_cpu_bitmap(&mut overlay, false).unwrap();
    let reduced = if mixed {
        eprintln!("promoted,{}", scene.promoted_count(1.489));
        Some(
            scene
                .reduced_underlay(&overlay, page)
                .expect("no shapes promoted"),
        )
    } else {
        None
    };
    eprintln!("phase,scene,{}", start.elapsed().as_micros());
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
    } = Worker::new(d.clone(), q.clone(), W, H, scene).unwrap();
    let top = &targets[0];
    let output = &targets[1];
    let cpu = d.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: top.size(),
        dimension: wgpu::TextureDimension::D2,
        mip_level_count: 1,
        sample_count: 1,
        format: top.format(),
        usage: top.usage(),
        view_formats: &[],
    });
    let mut painter = Renderer::new(&d, top.format(), Default::default());
    let register = |p: &mut Renderer, t: &wgpu::Texture| {
        p.register_native_texture(
            &d,
            &t.create_view(&Default::default()),
            wgpu::FilterMode::Linear,
        )
    };
    let top_id = register(&mut painter, top);
    let mut original = mixed.then(|| {
        let texture = d.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: top.size(),
            dimension: wgpu::TextureDimension::D2,
            mip_level_count: 1,
            sample_count: 1,
            format: top.format(),
            usage: top.usage(),
            view_formats: &[],
        });
        let renderer = MapRenderer::new(&d, &texture).unwrap();
        let id = register(&mut painter, &texture);
        (texture, renderer, id)
    });
    let cpu_id = register(&mut painter, &cpu);
    let mut images = Vec::new();
    let mut current: Option<(wgpu::Texture, TextureId)> = None;
    let home = if std::env::var_os("EXTREME_BLUR_VIEW").is_some() {
        Camera {
            zoom: 1.84,
            x: -490.,
            y: 1710.,
        }
    } else {
        Camera {
            zoom: 1.4890636205673218,
            x: -206.,
            y: 1227.,
        }
    };
    if let Some(reduced) = reduced.as_ref() {
        let active = |d: &Document| {
            d.pages[0].layers[1]
                .shapes
                .iter()
                .filter(|s| {
                    s.effects.iter().any(|fx| {
                        matches!(fx, tracedraw_core::live::Effect::GaussianBlur { radius, .. }
                if (radius * home.zoom).round() > 0.)
                    })
                })
                .count()
        };
        eprintln!(
            "blur_view,{},{},{}",
            home.zoom,
            scene.promoted_count(home.zoom),
            active(&overlay).saturating_sub(active(reduced))
        );
    }
    let mut route = vec![("home", home)];
    for i in 1..=10 {
        route.push((
            "pan",
            Camera {
                x: home.x + 53. * i as f64,
                y: home.y + 37. * i as f64,
                ..home
            },
        ));
    }
    route.push(("return", home));
    route.push((
        "zoom",
        Camera {
            zoom: 1.4899176359176636,
            ..home
        },
    ));
    route.push(("zoomback", home));
    route.push((
        "mip",
        Camera {
            zoom: 0.7,
            x: 100.,
            y: 750.,
        },
    ));
    route.push(("mipback", home));
    let quick = std::env::var_os("EXTREME_PAN_ONLY").is_some();
    let coverage = mixed && std::env::var_os("EXTREME_COLOR_PROBE").is_some();
    let monitor = std::env::var_os("EXTREME_JOB_MONITOR");
    if quick {
        route.truncate(11);
    }
    let rounds = std::env::var("EXTREME_ROUNDS")
        .ok()
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(2);
    let draw = |s: &mut _, w, h, c| scene.draw(s, w, h, c);
    let suffix = |s: &mut _, w, h, c| scene.draw_suffix(s, w, h, c);
    let mut home_pixels = None;
    for rep in 0..=rounds {
        for (i, &(name, c)) in route.iter().enumerate() {
            if coverage && i > 7 {
                break;
            }
            if coverage && i != 0 && i != 7 {
                renderer.render(&d, &q, top, c, draw).unwrap();
                if let Some((texture, old, _)) = &mut original {
                    old.render(&d, &q, texture, c, suffix).unwrap();
                }
                continue;
            }
            if quick && rep == 0 && i > 0 {
                // Prime the vector tiles. The home pair above warmed both
                // lower-layer paths and uploaded the shared source level.
                renderer.render(&d, &q, top, c, draw).unwrap();
                if let Some((texture, old, _)) = &mut original {
                    old.render(&d, &q, texture, c, suffix).unwrap();
                }
                d.poll(wgpu::PollType::wait_indefinitely()).unwrap();
                continue;
            }
            let deadline = Instant::now() + Duration::from_secs(180);
            loop {
                let gated = monitor.as_ref().filter(|_| quick && rep > 0);
                let mut rows = Vec::new();
                let epoch = gated.map(|path| loop {
                    assert!(Instant::now() < deadline, "no quiet interval");
                    if let Ok(bytes) = std::fs::read(path) {
                        if bytes.last() == Some(&b'I') {
                            break bytes.len();
                        }
                    }
                    std::thread::sleep(Duration::from_millis(100));
                });
                let start = Instant::now();
                let work = renderer.render(&d, &q, top, c, draw).unwrap();
                d.poll(wgpu::PollType::wait_indefinitely()).unwrap();
                let vector = start.elapsed().as_micros();
                eprintln!("vector,{rep},{i},{name},{vector},{work:?}");
                if rep == 0 && matches!(i, 1 | 5 | 10) {
                    let cached = pixels(&d, &q, top);
                    let mut fresh = MapRenderer::new(&d, output).unwrap();
                    assert_eq!(fresh.render(&d, &q, output, c, draw).unwrap(), Work::Full);
                    let reference = pixels(&d, &q, output);
                    let mut edges = 0usize;
                    let mut other = 0usize;
                    let mut max = 0u8;
                    for (j, (a, b)) in cached
                        .chunks_exact(4)
                        .zip(reference.chunks_exact(4))
                        .enumerate()
                    {
                        if a == b {
                            continue;
                        }
                        let x = (j as i64 % i64::from(W) - c.x.floor() as i64).rem_euclid(384);
                        let y = (j as i64 / i64::from(W) - c.y.floor() as i64).rem_euclid(384);
                        if x < 2 || y < 2 || x >= 382 || y >= 382 {
                            edges += 1;
                        } else {
                            other += 1;
                        }
                        for k in 0..4 {
                            max = max.max(a[k].abs_diff(b[k]));
                        }
                    }
                    eprintln!("seam,{i},{edges},{other},{max}");
                }
                let mut reference: Option<Vec<u8>> = None;
                let mut cpu_layers = [Vec::new(), Vec::new()];
                for separated in [(i + rep as usize) % 2 == 1, (i + rep as usize) % 2 == 0] {
                    let (vector, top_id) = if let Some((texture, old, id)) =
                        original.as_mut().filter(|_| !separated)
                    {
                        let then = Instant::now();
                        old.render(&d, &q, texture, c, suffix).unwrap();
                        d.poll(wgpu::PollType::wait_indefinitely()).unwrap();
                        (then.elapsed().as_micros(), *id)
                    } else {
                        (vector, top_id)
                    };
                    let start = Instant::now();
                    let mut layers = Vec::with_capacity(3);
                    if separated || mixed {
                        let r = resident_image(&base, &d, &q, c.zoom, &mut images)
                            .expect("map level exceeds the device budget");
                        if current.as_ref().is_none_or(|(t, _)| t != &r.texture) {
                            if let Some((_, id)) = current.take() {
                                painter.free_texture(&id);
                            }
                            current = Some((r.texture.clone(), register(&mut painter, &r.texture)));
                        }
                        let at = |x: f64, y: f64| {
                            egui::pos2((c.x + x * c.zoom) as f32, (c.y - y * c.zoom) as f32)
                        };
                        let rect = egui::Rect::from_min_max(
                            at(r.rect.x0, r.rect.y1),
                            at(r.rect.x1, r.rect.y0),
                        );
                        layers.push((current.as_ref().unwrap().1, Some(rect)));
                    }
                    let base_us = start.elapsed().as_micros();
                    let opts = RenderOptions {
                        width: W,
                        height: H,
                        view: ViewTransform {
                            zoom: c.zoom,
                            origin_x: c.x,
                            origin_y: c.y,
                            stretch_y: 1.,
                        },
                        draft: true,
                        paper: !separated && !mixed,
                        ..Default::default()
                    };
                    let input = if separated && scene.promoted_count(c.zoom) > 0 {
                        reduced.as_ref().unwrap()
                    } else if mixed || separated {
                        &overlay
                    } else {
                        &lower
                    };
                    let pix = render_page(input, page, &opts).unwrap();
                    let raster = start.elapsed().as_micros() - base_us;
                    q.write_texture(
                        cpu.as_image_copy(),
                        pix.data(),
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(W * 4),
                            rows_per_image: None,
                        },
                        cpu.size(),
                    );
                    layers.extend([(cpu_id, None), (top_id, None)]);
                    present_layers(&d, &q, &mut painter, &layers, output);
                    let elapsed = start.elapsed().as_micros();
                    rows.push(format!(
                        "frame,{rep},{i},{name},{separated},{elapsed},{vector},{base_us},{raster}"
                    ));
                    if rep == 0 {
                        let rgba = pixels(&d, &q, output);
                        if coverage {
                            cpu_layers[usize::from(separated)] = pix.data().to_vec();
                        }
                        if separated && c == home {
                            if let Some(first) = &home_pixels {
                                let changed = rgba
                                    .chunks_exact(4)
                                    .zip(Vec::<u8>::as_slice(first).chunks_exact(4))
                                    .filter(|(a, b)| a != b)
                                    .count();
                                eprintln!("return,{i},{changed}");
                            } else {
                                home_pixels = Some(rgba.clone());
                            }
                        }
                        if let Some(previous) = reference.take() {
                            if coverage {
                                present_layers(&d, &q, &mut painter, &layers[..1], output);
                                let base = pixels(&d, &q, output);
                                let old = pixels(&d, &q, &original.as_ref().unwrap().0);
                                let new = pixels(&d, &q, top);
                                let mut isolated = 0;
                                let mut alpha_diff = 0;
                                let mut explained = 0;
                                let mut worst = (0, 0, 0, 0, 0, 0);
                                for j in (0..rgba.len()).step_by(4) {
                                    let delta = (0..3)
                                        .map(|k| rgba[j + k].abs_diff(previous[j + k]))
                                        .max()
                                        .unwrap();
                                    if delta <= 3 {
                                        continue;
                                    }
                                    let a = cpu_layers[0][j + 3];
                                    let b = new[j + 3];
                                    if delta > worst.0 {
                                        worst = (
                                            delta,
                                            j / 4 % W as usize,
                                            j / 4 / W as usize,
                                            a,
                                            b,
                                            old[j + 3].max(cpu_layers[1][j + 3]),
                                        );
                                    }
                                    if old[j + 3] != 0 || cpu_layers[1][j + 3] != 0 {
                                        continue;
                                    }
                                    isolated += 1;
                                    alpha_diff += usize::from(a != b);
                                    // Infer the paint from the better-covered sample,
                                    // then predict the RGB change from coverage alone.
                                    let ink = if a > b { &cpu_layers[0] } else { &new };
                                    let predicted = (0..3).all(|k| {
                                        let paint = f64::from(ink[j + k]) * 255.
                                            / f64::from(a.max(b).max(1));
                                        let expected = (paint - f64::from(base[j + k]))
                                            * (f64::from(b) - f64::from(a))
                                            / 255.;
                                        let actual = if separated {
                                            f64::from(rgba[j + k]) - f64::from(previous[j + k])
                                        } else {
                                            f64::from(previous[j + k]) - f64::from(rgba[j + k])
                                        };
                                        (actual - expected).abs() <= 2.
                                    });
                                    explained += usize::from(predicted);
                                }
                                eprintln!("coverage_probe,{i},{isolated},{alpha_diff},{explained},{worst:?}");
                            }
                            let mut max = 0u8;
                            let mut alpha = 0usize;
                            let mut changed = 0usize;
                            let mut total = 0u64;
                            for (a, b) in rgba.chunks_exact(4).zip(previous.chunks_exact(4)) {
                                alpha += usize::from(a[3] != b[3]);
                                let mut peak = 0;
                                for j in 0..3 {
                                    let diff = a[j].abs_diff(b[j]);
                                    total += u64::from(diff);
                                    peak = peak.max(diff);
                                }
                                changed += usize::from(peak > 3);
                                max = max.max(peak);
                            }
                            eprintln!("diff,{i},{name},{max},{alpha},{changed},{total}");
                        } else {
                            reference = Some(rgba);
                        }
                    }
                }
                if let Some(path) = gated {
                    std::thread::sleep(Duration::from_millis(320));
                    if std::fs::read(path).ok().map(|b| b.len()) != epoch {
                        eprintln!("retry,{rep},{i}");
                        continue;
                    }
                }
                for row in rows {
                    eprintln!("{row}");
                }
                break;
            }
        }
    }
}
