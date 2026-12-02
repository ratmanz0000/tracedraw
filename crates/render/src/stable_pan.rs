//! Same-scale canvas pixels must not depend on the viewport or strip edge.

use super::{Pixmap, RenderOptions};
use std::collections::VecDeque;
use std::sync::{atomic::AtomicBool, Arc, Mutex};
use tiny_skia::IntRect;

const SIDE: i64 = 256;
const KEEP: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    x: i64,
    y: i64,
    zoom: u64,
    margin: u32,
    flags: [bool; 6],
}

#[derive(Default)]
pub(super) struct Cache(Mutex<VecDeque<(Key, Arc<Pixmap>)>>);

impl Cache {
    pub(super) fn contains_at(&self, opts: &RenderOptions, [x, y]: [u32; 2], margin: u32) -> bool {
        let v = opts.view;
        if v.stretch_y != 1.0
            || [v.origin_x, v.origin_y].iter().any(|v| !v.is_finite() || v.abs() >= 16_000_000.0 || v.fract() != 0.0)
        {
            return false;
        }
        let tile = |p: u32, origin: f64| {
            (i64::from(p) - origin as i64).div_euclid(SIDE) * SIDE
        };
        let key = Key {
            x: tile(x, v.origin_x),
            y: tile(y, v.origin_y),
            zoom: v.zoom.to_bits(),
            margin,
            flags: [opts.wireframe, opts.simulate_overprints, opts.complex_effects, opts.anti_alias, opts.draft, opts.paper],
        };
        self.0.lock().is_ok_and(|entries| entries.iter().any(|(k, _)| *k == key))
    }

    pub(super) fn patch(
        &self,
        opts: &RenderOptions,
        [x0, y0, x1, y1]: [u32; 4],
        margin: u32,
        cancel: &AtomicBool,
        paint: impl Fn(&RenderOptions) -> Option<Pixmap>,
    ) -> Option<Pixmap> {
        let (w, h) = (x1.checked_sub(x0)?, y1.checked_sub(y0)?);
        let mut out = None;
        let stride = w as usize * 4;
        self.visit(
            opts,
            [x0, y0, x1, y1],
            margin,
            cancel,
            paint,
            |[x, y], tile, clip| {
                if out.is_none() {
                    out = Pixmap::new(w, h);
                }
                let out = out.as_mut()?;
                let bytes = clip.width() as usize * 4;
                let src_stride = tile.width() as usize * 4;
                for row in 0..clip.height() as usize {
                    let src = (clip.y() as usize + row) * src_stride + clip.x() as usize * 4;
                    let dst = ((y - y0) as usize + row) * stride + (x - x0) as usize * 4;
                    out.data_mut()
                        .get_mut(dst..dst + bytes)?
                        .copy_from_slice(tile.data().get(src..src + bytes)?);
                }
                Some(())
            },
        )?;
        out
    }

    pub(super) fn visit(
        &self,
        opts: &RenderOptions,
        [x0, y0, x1, y1]: [u32; 4],
        margin: u32,
        cancel: &AtomicBool,
        paint: impl Fn(&RenderOptions) -> Option<Pixmap>,
        mut ready: impl FnMut([u32; 2], &Pixmap, IntRect) -> Option<()>,
    ) -> Option<()> {
        let v = opts.view;
        if v.stretch_y != 1.0
            || !v.zoom.is_finite()
            || v.zoom <= 0.0
            || [v.origin_x, v.origin_y]
                .iter()
                .any(|v| !v.is_finite() || v.abs() >= 16_000_000.0 || v.fract() != 0.0)
            || margin > 128
            || u64::from(opts.width) * u64::from(opts.height) > 8 * 1024 * 1024
        {
            return None;
        }
        let origin = [v.origin_x as i64, v.origin_y as i64];
        let (left, top) = (i64::from(x0) - origin[0], i64::from(y0) - origin[1]);
        let (right, bottom) = (i64::from(x1) - origin[0], i64::from(y1) - origin[1]);
        let flags = [
            opts.wireframe,
            opts.simulate_overprints,
            opts.complex_effects,
            opts.anti_alias,
            opts.draft,
            opts.paper,
        ];
        // Use identical input bounds for the scan converter no matter
        // which part of a tile the caller wants. The halo keeps clipping
        // and local effects away from its published edges.
        for y in (top.div_euclid(SIDE) * SIDE..bottom).step_by(SIDE as usize) {
            for x in (left.div_euclid(SIDE) * SIDE..right).step_by(SIDE as usize) {
                if super::is_cancelled(Some(cancel)) {
                    return None;
                }
                let key = Key {
                    x,
                    y,
                    zoom: v.zoom.to_bits(),
                    margin,
                    flags,
                };
                let hit = {
                    let mut entries = self.0.lock().ok()?;
                    let hit = entries
                        .iter()
                        .position(|(k, _)| *k == key)
                        .and_then(|i| entries.remove(i));
                    hit.map(|entry| {
                        let tile = Arc::clone(&entry.1);
                        entries.push_back(entry);
                        tile
                    })
                };
                let tile = if let Some(hit) = hit {
                    hit
                } else {
                    let mut tile = opts.clone();
                    tile.width = SIDE as u32 + 2 * margin;
                    tile.height = tile.width;
                    tile.view.origin_x = f64::from(margin) - x as f64;
                    tile.view.origin_y = f64::from(margin) - y as f64;
                    let center =
                        IntRect::from_xywh(margin as i32, margin as i32, SIDE as u32, SIDE as u32)?;
                    let tile = Arc::new(paint(&tile)?.clone_rect(center)?);
                    if super::is_cancelled(Some(cancel)) {
                        return None;
                    }
                    let mut entries = self.0.lock().ok()?;
                    if entries.len() == KEEP {
                        entries.pop_front();
                    }
                    entries.push_back((key, Arc::clone(&tile)));
                    tile
                };
                let (a, b) = (x.max(left), y.max(top));
                let clip = IntRect::from_xywh(
                    (a - x) as i32,
                    (b - y) as i32,
                    (right.min(x + SIDE) - a) as u32,
                    (bottom.min(y + SIDE) - b) as u32,
                )?;
                if super::is_cancelled(Some(cancel)) {
                    return None;
                }
                ready(
                    [(a + origin[0]) as u32, (b + origin[1]) as u32],
                    &tile,
                    clip,
                )?;
            }
        }
        (!super::is_cancelled(Some(cancel))).then_some(())
    }
}
