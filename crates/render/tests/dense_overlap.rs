#![cfg(not(target_arch = "wasm32"))]

use std::cell::Cell;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Instant;
use tracedraw_core::geometry::{Rect, Size};
use tracedraw_core::{Color, Document, Fill, Shadow, Shape, ShapeKind, SharedBytes};
use tracedraw_render::{
    visit_pan_chunks_in_viewport, ProgressivePage, RenderOptions, ViewTransform,
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counts {
    hits: u32,
    misses: u32,
    evictions: u32,
}

thread_local! { static COUNTS: Cell<Counts> = Cell::default(); }
struct TileEvents;

impl log::Log for TileEvents {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == "tracedraw::tile_cache"
    }
    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let event = record.args().to_string();
            COUNTS.with(|counts| {
                let mut n = counts.get();
                n.hits += u32::from(event.starts_with("hit "));
                n.misses += u32::from(event.starts_with("miss "));
                n.evictions += u32::from(event.starts_with("evict "));
                counts.set(n);
            });
        }
    }
    fn flush(&self) {}
}

fn workload(dense: bool) -> Document {
    let mut doc = Document::new("density", Size::new(4096.0, 256.0));
    let mut bitmap = tiny_skia::Pixmap::new(8, 8).unwrap();
    bitmap.fill(tiny_skia::Color::from_rgba8(17, 135, 212, 180));
    let png = SharedBytes::from(bitmap.encode_png().unwrap());
    for i in 0..1024 {
        // The only difference between the scenes is the position of the objects.
        let tile = if dense { 0 } else { i / 64 };
        let x = f64::from(tile * 256 + 60 + i % 8);
        let rect = Rect::new(x, 60.5, x + 88.25, 151.25);
        let kind = match i % 4 {
            0 => ShapeKind::Rect {
                rect,
                radius: 5.0,
                corners: None,
            },
            1 => ShapeKind::Ellipse { rect, arc: None },
            2 => ShapeKind::Polygon {
                rect,
                points: 7,
                sharpness: 0.5,
                complex: None,
                twist: 0.2,
                bend: 0.0,
            },
            _ => ShapeKind::Bitmap {
                rect,
                width_px: 8,
                height_px: 8,
                png: png.clone(),
                fx: None,
            },
        };
        let mut shape = Shape::new(doc.ids_mut().shape(), kind);
        shape.opacity = 0.58;
        shape.fill = Fill::Solid(Color::rgb8(67, (i % 254) as u8, 126));
        shape.stroke = None;
        if i % 16 == 0 {
            shape.shadow = Some(Shadow::default());
        }
        doc.pages[0].layers[0].shapes.push(shape);
    }
    doc
}

#[test]
#[ignore = "trace and time cold, warm and evicted mixed translucent tiles"]
fn dense_overlap_separates_tile_repainting_from_capacity() {
    log::set_logger(&TileEvents).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    for dense in [true, false] {
        let doc = Arc::new(workload(dense));
        let page = doc.pages[0].id;
        let prepared = ProgressivePage::new_stable_pan(doc.clone(), page);
        let stop = AtomicBool::new(false);
        let paint = |world_tile: i32| {
            let view = ViewTransform {
                zoom: 1.0,
                origin_x: -f64::from(world_tile * 256),
                origin_y: 256.0,
                stretch_y: 1.0,
            };
            let opts = RenderOptions {
                width: 256,
                height: 256,
                view,
                ..Default::default()
            };
            let viewport = [0, 0, 256, 256];
            COUNTS.with(|c| c.set(Counts::default()));
            let start = Instant::now();
            let mut rgba = Vec::new();
            visit_pan_chunks_in_viewport(
                &doc,
                page,
                &opts,
                &[viewport],
                &stop,
                Some(&prepared),
                viewport,
                |at, pixels| {
                    assert_eq!(at, [0, 0]);
                    rgba = pixels.take();
                    Some(())
                },
            )
            .unwrap();
            (rgba, COUNTS.with(Cell::get), start.elapsed())
        };
        // Resolve the scene and index once without touching the measured tile.
        paint(-1);
        let (cold, cold_events, cold_time) = paint(0);
        let (warm, warm_events, warm_time) = paint(0);
        assert_eq!(
            cold_events,
            Counts {
                misses: 1,
                ..Counts::default()
            }
        );
        assert_eq!(
            warm_events,
            Counts {
                hits: 1,
                ..Counts::default()
            }
        );
        assert!(cold.chunks_exact(4).any(|p| p[3] > 0));
        assert_eq!(cold, warm);
        let mut evictions = 0;
        for i in 1..=64 {
            evictions += paint(i).1.evictions;
        }
        let (after, revisit_events, revisit_time) = paint(0);
        assert!(evictions > 0);
        assert_eq!(revisit_events.misses, 1);
        assert_eq!(after, cold);
        eprintln!("dense={dense} objects=1024 visible_objects={} cold_us={} warm_us={} revisit_us={} cold={cold_events:?} warm={warm_events:?} intervening_evictions={evictions} revisit={revisit_events:?}",
            if dense {1024} else {64}, cold_time.as_micros(), warm_time.as_micros(), revisit_time.as_micros());
    }
}
