//! Work and local paths for one immutable screen snapshot. Pixel size alone
//! does not predict the cost of a dense view.
use super::{is_cancelled, PaintLayer, ProgressivePage, Shape, ShapeKind};
use std::sync::{atomic::AtomicBool, Arc};
use tracedraw_core::live::ContourCache;

#[derive(Default)]
pub(super) struct ScreenWork {
    pub(super) contours: Option<Arc<ContourCache>>,
    objects: usize,
    cost: usize,
}

impl ScreenWork {
    fn visit(
        &mut self,
        s: &Shape,
        register: bool,
        depth: usize,
        cancel: Option<&AtomicBool>,
    ) -> Option<()> {
        if is_cancelled(cancel) {
            return None;
        }
        if !s.visible || depth >= 64 {
            return Some(());
        }
        self.objects = self.objects.saturating_add(1);
        // Only a scheduling estimate. Never use it to select paint quality.
        let weight = if !s.effects.is_empty() {
            32
        } else if s.shadow.is_some() {
            8
        } else {
            1
        };
        self.cost = self.cost.saturating_add(weight);
        if register && !s.effects.is_empty() {
            ContourCache::register(&mut self.contours, s);
        }
        match &s.kind {
            ShapeKind::Group { children } => {
                for child in children {
                    self.visit(child, register, depth + 1, cancel)?;
                }
            }
            ShapeKind::ClipFrame { frame, contents } => {
                self.visit(frame, register, depth + 1, cancel)?;
                for child in contents {
                    self.visit(child, register, depth + 1, cancel)?;
                }
            }
            _ => {}
        }
        Some(())
    }

    pub(super) fn split(&self, w: u32, h: u32, free: Option<usize>) -> bool {
        // Keep small patches serial. Account for the index and padded bands
        // before promoting a small viewport to the normal band scheduler.
        let pixels = (w as usize).saturating_mul(h as usize);
        let estimate = self
            .objects
            .saturating_mul(512)
            .saturating_add(pixels.saturating_mul(12));
        h >= 128
            && pixels >= 64 * 1024
            && self.cost >= 8192
            && free.is_some_and(|bytes| estimate <= bytes / 8)
    }
}

impl ProgressivePage {
    // Pan indexing and the cold zoom can finish concurrently. Publish only
    // one path store, before either worker starts fitting curves.
    pub(super) fn share_contours(&self, contours: &mut Option<Arc<ContourCache>>) {
        if let Some(cache) = contours.take() {
            *contours = Some(self.contour_paths.get_or_init(|| cache).clone());
        }
    }

    pub(super) fn screen_work(
        &self,
        layers: &[PaintLayer<'_>],
        cancel: Option<&AtomicBool>,
    ) -> Option<&ScreenWork> {
        if let Some(work) = self.work.get() {
            return Some(work);
        }
        let paths = self.contour_paths.get();
        let mut work = ScreenWork {
            contours: paths.cloned(),
            ..Default::default()
        };
        for layer in layers.iter().filter(|l| l.visible) {
            let register = paths.is_none() && matches!(layer, std::borrow::Cow::Borrowed(_));
            for shape in &layer.shapes {
                work.visit(shape, register, 0, cancel)?;
            }
        }
        // Never publish an incomplete registration when a wheel tick cancels.
        if is_cancelled(cancel) {
            return None;
        }
        self.share_contours(&mut work.contours);
        let _ = self.work.set(work);
        self.work.get()
    }
}

#[test]
fn dense_views_use_two_bands_only_when_the_index_fits() {
    let mut work = ScreenWork {
        objects: 256,
        cost: 256,
        contours: None,
    };
    assert!(!work.split(519, 427, Some(1 << 30)));
    work.cost = 256 * 32;
    assert!(work.split(519, 427, Some(1 << 30)));
    assert!(!work.split(519, 427, None));
    assert!(!work.split(519, 427, Some(1 << 20)));
    assert!(!work.split(519, 64, Some(1 << 30)));
}

#[test]
fn cancelled_snapshot_then_two_zooms_and_pan_share_contours() {
    use super::{
        prepare_page_boxes, render_page_whole, Document, ProgressivePage, RenderOptions,
        ViewTransform,
    };
    use tracedraw_core::{live::Effect, Color, Fill, Rect, Shadow, ShapeId};
    let mut doc = Document::default();
    let page = doc.pages[0].id;
    let mut shape = Shape::new(
        ShapeId(99),
        ShapeKind::Rect {
            rect: Rect::new(12., 14., 43., 48.),
            radius: 0.,
            corners: None,
        },
    );
    shape.fill = Fill::Solid(Color::BLACK);
    shape.opacity = 0.6;
    shape.shadow = Some(Shadow::default());
    shape.effects.push(Effect::Contour {
        steps: 2,
        offset: 1.,
        outside: true,
        to_center: false,
        both: false,
        fill_to: Color::WHITE,
        outline_to: None,
        fill_end_to: None,
        color_blend: 0,
        corners: None,
        accel_objects: 0.,
        accel_colors: 0.,
    });
    doc.pages[0].layers[0].shapes.push(shape);
    let doc = Arc::new(doc);
    let p = ProgressivePage::new(doc.clone(), page);
    let layers = p.layers().unwrap();
    assert!(p
        .screen_work(&layers, Some(&AtomicBool::new(true)))
        .is_none());
    assert!(p.work.get().is_none());
    let mut first = None;
    for zoom in [1., 1.5] {
        let opts = RenderOptions {
            width: 100,
            height: 100,
            on_screen: true,
            paper: false,
            view: ViewTransform {
                zoom,
                origin_x: 0.,
                origin_y: 100.,
                stretch_y: 1.,
            },
            ..Default::default()
        };
        let expected = render_page_whole(&doc, page, &opts, None).unwrap();
        let image = p.render_underlay(&opts, &AtomicBool::new(false)).unwrap();
        assert_eq!(image.data(), expected.data());
        let cache = p.work.get().unwrap().contours.as_ref().unwrap();
        assert!(Arc::ptr_eq(
            first.get_or_insert_with(|| cache.clone()),
            cache
        ));
    }
    let boxes = prepare_page_boxes(&layers, None, None, &doc.symbols, true, Some(&p)).unwrap();
    assert!(Arc::ptr_eq(
        &first.unwrap(),
        boxes.contours.as_ref().unwrap()
    ));
}
