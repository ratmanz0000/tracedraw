//! Immutable allocation decisions shared by every band of a frame.
use super::{memory, FrameImageLease, ImageKey, FRAME_IMAGE};
use crate::{Affine, PaintLayer, RenderOptions, Shape, ShapeKind};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Default)]
pub(crate) struct Inputs(Vec<Input>);

struct Input {
    id: u64,
    size: (u32, u32),
    placement: Affine,
    tileable: bool,
    pattern: bool,
}

impl Inputs {
    pub(crate) fn note(&mut self, shape: &Shape, transform: Affine) {
        if !shape.visible || shape.opacity <= 0.0 {
            return;
        }
        for fill in std::iter::once(&shape.fill).chain(shape.extra_fills.iter()) {
            let tracedraw_core::Fill::Pattern(pattern) = fill else {
                continue;
            };
            let tracedraw_core::Pattern::Bitmap {
                png,
                width_px,
                height_px,
                ..
            } = pattern
            else {
                continue;
            };
            let (w, h) = (*width_px, *height_px);
            if w == 0 || h == 0 {
                continue;
            }
            let settings = pattern.placement().sanitized();
            let to_page = if settings.transform_with_object {
                transform * settings.place()
            } else {
                settings.place()
            };
            self.0.push(Input {
                id: png.buffer_id(),
                size: (w, h),
                pattern: true,
                placement: to_page
                    * crate::bitmap_pixels_to_pattern_tile(pattern.tile_size(), w, h),
                tileable: matches!(png.get(28), Some(0 | 1)) && w <= 65536 && h <= 65536,
            });
        }
        let ShapeKind::Bitmap {
            rect,
            width_px,
            height_px,
            png,
            ..
        } = &shape.kind
        else {
            return;
        };
        let (w, h) = (*width_px, *height_px);
        if w == 0 || h == 0 || !shape.visible || shape.opacity <= 0.0 {
            return;
        }
        let placement = transform
            * Affine::new([
                rect.width() / f64::from(w),
                0.,
                0.,
                -rect.height() / f64::from(h),
                rect.x0,
                rect.y1,
            ]);
        self.0.push(Input {
            id: png.buffer_id(),
            size: (w, h),
            placement,
            pattern: false,
            tileable: matches!(png.get(28), Some(0 | 1)) && w <= 65536 && h <= 65536,
        });
    }

    fn collect(&mut self, shape: &Shape, parent: Affine) {
        if !shape.visible || shape.opacity <= 0.0 {
            return;
        }
        let t = parent * shape.transform;
        match &shape.kind {
            ShapeKind::Group { children } => {
                for child in children {
                    self.collect(child, t);
                }
            }
            ShapeKind::ClipFrame { contents, frame } => {
                self.collect(frame, t);
                for child in contents {
                    self.collect(child, t);
                }
            }
            _ => self.note(shape, t),
        }
    }

    fn demands(&self, opts: &RenderOptions) -> HashMap<ImageKey, (usize, bool)> {
        let mut needs: HashMap<ImageKey, (usize, bool)> = HashMap::new();
        for item in &self.0 {
            let (w, h) = item.size;
            let full = opts.view.affine() * item.placement;
            if !item.pattern
                && crate::bitmap_misses_target(
                    full,
                    (w as f64, h as f64),
                    (opts.width, opts.height),
                )
            {
                continue;
            }
            let [a, b, c, d, _, _] = full.as_coeffs();
            let upright = b.abs() < 1e-9 && c.abs() < 1e-9;
            let level = crate::bitmap_level(full);
            let mut add = |level: u32, sharp: bool| {
                let scale = 1u32 << level;
                let size = (w.div_ceil(scale) as usize)
                    .saturating_mul(h.div_ceil(scale) as usize)
                    .saturating_mul(if sharp { 8 } else { 4 });
                let tiled = item.tileable;
                let entry = needs.entry((item.id, level)).or_insert((size, tiled));
                entry.0 = entry.0.max(size);
                entry.1 &= tiled;
            };
            add(
                level,
                !item.pattern
                    && level > 0
                    && opts.draft
                    && opts.effective_draft_quality().sharpen_reduced,
            );
            if item.pattern {
                continue;
            }
            if upright && opts.smooth_bitmaps && !opts.draft {
                let fine = crate::quality_bitmap_ssaa::mip_for_minify(
                    a.abs().max(d.abs()),
                    super::MAX_LEVEL,
                );
                if fine != level {
                    add(fine, false);
                }
            }
            if !upright && opts.smooth_bitmaps && !opts.draft {
                let (base, next) = crate::quality_bitmap_ssaa::bitmap_lod(full, super::MAX_LEVEL);
                add(base, false);
                if let Some((extra, _)) = next {
                    add(extra, false);
                }
            }
        }
        needs
    }
}

#[derive(Default)]
pub(crate) struct Plan {
    windows: HashSet<ImageKey>,
    failed: std::sync::atomic::AtomicBool,
    pub(crate) bytes: usize,
}

impl Plan {
    #[cfg(test)]
    fn choose(needs: HashMap<ImageKey, (usize, bool)>, available: usize, workers: usize) -> Self {
        Self::choose_with_windows(needs, available, workers, false)
    }

    fn choose_with_windows(
        needs: HashMap<ImageKey, (usize, bool)>,
        available: usize,
        workers: usize,
        reuse: bool,
    ) -> Self {
        let required = needs
            .values()
            .fold(0usize, |sum, (n, _)| sum.saturating_add(*n));
        if !reuse && required <= available {
            return Self::default();
        }
        let count = needs.len();
        let mut items: Vec<_> = needs.into_iter().collect();
        // Protect sources which cannot use windowed decoding. Keep small
        // levels resident first. Tie breaking must not depend on hash order.
        items.sort_unstable_by_key(|&(key, (bytes, can_tile))| (can_tile, bytes, key));
        let mut left = available.saturating_sub(available / 3);
        let mut windows = HashSet::new();
        for (key, (bytes, can_tile)) in items {
            if can_tile && bytes > left {
                windows.insert(key);
            } else {
                left = left.saturating_sub(bytes);
            }
        }
        let bytes = (available / 3 / workers.max(1) / 2).min(crate::bitmap_tiles::MAX_WINDOW);
        log::trace!(target: "tracedraw::tile_cache",
            "raster plan levels={count} required={required} available={available} tiled={} window={bytes}",windows.len());
        Self {
            windows,
            bytes,
            ..Default::default()
        }
    }
}

impl FrameImageLease {
    pub(crate) fn planned(inputs: &Inputs, opts: &RenderOptions, workers: usize) -> Self {
        if opts.wireframe || inputs.0.is_empty() {
            return Self::default();
        }
        let mut needs = inputs.demands(opts);
        let available = memory::available();
        let levels = crate::bitmap_tiles::used_levels();
        let mut reuse: Vec<_> = needs
            .iter()
            .filter_map(|(&(source, target), &(_, tileable))| {
                (tileable
                    && levels
                        .iter()
                        .any(|&(id, level)| id == source && level <= target))
                .then_some((source, target))
            })
            .collect();
        if !reuse.is_empty() {
            // A complete RAM hit is cheaper than assembling a tiled window.
            let cache = super::cache();
            reuse.retain(|key| {
                cache
                    .map
                    .get(key)
                    .and_then(|entry| entry.slot.get())
                    .and_then(Option::as_ref)
                    .is_none()
            });
        }
        for key in &reuse {
            needs.remove(key);
        }
        let mut plan = Plan::choose_with_windows(needs, available, workers, !reuse.is_empty());
        plan.windows.extend(reuse);
        Self {
            plan,
            ..Default::default()
        }
    }
}

pub(crate) fn remaining() -> usize {
    memory::available()
}

pub(crate) fn window(key: ImageKey) -> Option<usize> {
    FRAME_IMAGE.with(|active| {
        let slot = active.borrow();
        let plan = &slot.as_ref()?.plan;
        plan.windows.contains(&key).then_some(plan.bytes)
    })
}

pub(crate) fn reject() {
    FRAME_IMAGE.with(|active| {
        if let Some(frame) = active.borrow().as_ref() {
            frame
                .plan
                .failed
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
}

pub(crate) fn failed() -> bool {
    FRAME_IMAGE.with(|active| {
        active
            .borrow()
            .as_ref()
            .is_some_and(|frame| frame.plan.failed.load(std::sync::atomic::Ordering::Relaxed))
    })
}

pub(crate) struct Scope;
impl Drop for Scope {
    fn drop(&mut self) {
        FRAME_IMAGE.with(|slot| {
            slot.replace(None);
        });
    }
}

pub(crate) fn single(
    inputs: Option<&Inputs>,
    layers: &[PaintLayer<'_>],
    opts: &RenderOptions,
) -> Option<Scope> {
    if opts.wireframe || FRAME_IMAGE.with(|s| s.borrow().is_some()) {
        return None;
    }
    let mut scanned = Inputs::default();
    let inputs = if let Some(inputs) = inputs {
        inputs
    } else {
        for layer in layers.iter().filter(|l| l.visible) {
            for shape in &layer.shapes {
                scanned.collect(shape, Affine::IDENTITY);
            }
        }
        &scanned
    };
    let lease = FrameImageLease::planned(inputs, opts, 1);
    FRAME_IMAGE.with(|slot| {
        slot.replace(Some(Arc::new(lease)));
    });
    Some(Scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_levels_trigger_windows_before_decode() {
        let needs = HashMap::from([
            ((1, 0), (32 << 20, true)),
            ((2, 0), (32 << 20, true)),
            ((1, 1), (8 << 20, true)),
        ]);
        assert!(Plan::choose(needs.clone(), 72 << 20, 4).windows.is_empty());
        let plan = Plan::choose(needs, 64 << 20, 4);
        assert_eq!(plan.windows, HashSet::from([(2, 0)]));
        assert!(plan.bytes * 8 <= (64 << 20) / 3);
    }

    #[test]
    fn first_image_cannot_bypass_budget() {
        let plan = Plan::choose(HashMap::from([((1, 0), (usize::MAX, true))]), 64 << 20, 1);
        assert!(plan.windows.contains(&(1, 0)));
    }
}
