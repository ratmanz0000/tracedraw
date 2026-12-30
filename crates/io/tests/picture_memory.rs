//! The pictures made for `.cdr` files (page previews, the thumbnail and
//! drop shadows) are encoded from the picture as rendered (#6599): they
//! keep its pixels, and a drop shadow's picture takes two pictures of
//! live memory while it is made, not four.
//! Run this binary alone: its allocator measures all threads.
#![cfg(not(target_arch = "wasm32"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use tracedraw_core::{geometry, Color, Document, Fill, Shape, ShapeId, ShapeKind};

struct Measured;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn added(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// Delegate allocations unchanged; only successful allocations count.
unsafe impl GlobalAlloc for Measured {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            added(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            added(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, size) };
        if !new.is_null() {
            if size >= layout.size() {
                added(size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - size, Ordering::Relaxed);
            }
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: Measured = Measured;

/// The most live memory `work` adds while it runs.
fn peak_of<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let out = work();
    (out, PEAK.load(Ordering::Relaxed).saturating_sub(baseline))
}

/// A square page of 100 mm with a rectangle that casts a soft shadow.
fn drawing() -> Document {
    let mut doc = Document::new("synthetic", geometry::Size::new(100.0, 100.0));
    let mut shape = Shape::new(
        ShapeId(1),
        ShapeKind::Rect {
            rect: geometry::Rect::new(20.0, 20.0, 80.0, 80.0),
            radius: 0.0,
            corners: None,
        },
    );
    shape.fill = Fill::Solid(Color::rgb8(32, 96, 160));
    shape.stroke = None;
    shape.shadow = Some(tracedraw_core::document::Shadow {
        offset: geometry::Vec2::new(4.0, -4.0),
        opacity: 0.6,
        blur: 3.0,
        ..Default::default()
    });
    doc.pages[0].layers[0].shapes.push(shape);
    doc
}

fn decoded(png: &[u8]) -> tiny_skia::Pixmap {
    tiny_skia::Pixmap::decode_png(png).expect("a PNG")
}

#[test]
fn pictures_for_files_are_encoded_from_the_picture_rendered() {
    let doc = drawing();
    let page = doc.pages[0].id;
    let side = 2048u32;

    // The page previews: the pixels of the page as rendered.
    let pages = tracedraw_io::page_pictures(&doc, side);
    let [(png, w, h)] = pages.as_slice() else {
        panic!("one page picture");
    };
    assert_eq!((*w, *h), (side, side));
    let dpi = f64::from(side) / (100.0 / 25.4);
    let rendered = tracedraw_render::render_page_image(&doc, page, dpi).expect("rendered");
    assert!(decoded(png).data() == rendered.data(), "the preview's pixels");

    // The thumbnail.
    let (png, w, h) = tracedraw_io::whole_page_picture(&doc, side).expect("a thumbnail");
    assert_eq!((decoded(&png).width(), decoded(&png).height()), (w, h));
    assert_eq!(w.max(h), side);

    // The drop shadows, with their soft, transparent edges.
    let (shadows, peak) = peak_of(|| tracedraw_io::shadow_pictures(&doc, 600.0));
    let [(id, _, png, w, h)] = shadows.as_slice() else {
        panic!("one shadow picture");
    };
    assert_eq!(*id, ShapeId(1));
    let picture = (w * h * 4) as usize;
    let mut on_page = doc.pages[0].layers[0].shapes[0].clone();
    on_page.absorb(geometry::Affine::IDENTITY);
    let (_, rendered) = tracedraw_render::render_shadow_image(&on_page, 600.0).expect("shadow");
    assert!(decoded(png).data() == rendered.data(), "the shadow's pixels");
    assert!(rendered.pixels().iter().any(|p| p.alpha() > 0 && p.alpha() < 255));
    // The shadow as rendered and what the encoder takes: two pictures.
    // Two more copies of the pixels were made on the way.
    assert!(peak < picture * 3, "shadows: {peak} bytes live for a picture of {picture}");
}
