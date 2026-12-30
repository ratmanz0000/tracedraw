//! Same-scale canvas pixels must not depend on the viewport or strip edge.

use super::{work_queue, Pixmap, RenderOptions};
use lru::LruCache;
use std::sync::{atomic::AtomicBool, Arc, Mutex};
use tiny_skia::IntRect;

fn tile_workers(visible: bool, jobs: usize, available: usize) -> usize {
    if !visible {
        // Only use spare capacity for speculative strips.
        return jobs.div_ceil(6).clamp(1, 3).min((available / 3).max(1));
    }
    if jobs < 3 { return 1; }
    // Leave space for UI and compositing. The shared admission controller
    // and scratch-memory reservation can further reduce this request.
    let cap = available.saturating_sub(1).clamp(2, 12).min(available.max(1));
    // One exposed 4K edge is typically 8-16 tiles. Split the
    // latency-sensitive first row across workers before the next
    // camera sample arrives. Speculative work uses a smaller cap.
    jobs.div_ceil(2).min(8).max(jobs.div_ceil(3)).min(cap)
}

fn tile_order(start: work_queue::Start, jobs: usize, columns: i64, base: [i64; 2]) -> Vec<usize> {
    let work_queue::Start::Near([x, y]) = start else { return Vec::new() };
    if jobs > 4096 { return Vec::new(); }
    let mut order: Vec<_> = (0..jobs).collect();
    let cx = (i64::from(x) - base[0]).div_euclid(SIDE);
    let cy = (i64::from(y) - base[1]).div_euclid(SIDE);
    order.sort_unstable_by_key(|&i| {
        let dx = i as i64 % columns - cx;
        let dy = i as i64 / columns - cy;
        (dx * dx + dy * dy, i)
    });
    order
}

const SIDE: i64 = 256;
const KEEP: usize = 64;
const MAX_REQUEST_PIXELS: u64 = 8 * 1024 * 1024;

/// A large landing can leave the second CPU slot idle for a whole tile.
/// Count visible area only, so a large reserve or a small hole in an
/// otherwise resident view still gets the low latency inline start.
pub(super) fn zoom_start(
    first: Option<[u32; 4]>,
    [left, top, right, bottom]: [u32; 4],
) -> work_queue::Start {
    if let Some([x, y, r, b]) = first {
        let w = right.min(r).saturating_sub(left.max(x));
        let h = bottom.min(b).saturating_sub(top.max(y));
        if u64::from(w) * u64::from(h) >= 12 * (SIDE as u64).pow(2) {
            return work_queue::Start::Parallel;
        }
    }
    work_queue::Start::FirstInline
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    x: i64,
    y: i64,
    zoom: u64,
    margin: u32,
    flags: [bool; 6],
    quality: super::DraftQuality,
    smooth_bitmaps: bool,
}

struct Tile {
    pixels: Arc<Pixmap>,
    reserve: bool,
}

pub(super) struct Cache(Mutex<LruCache<Key, Tile>>, pub(super) std::sync::atomic::AtomicBool);

impl Default for Cache {
    fn default() -> Self {
        Self(Mutex::new(LruCache::unbounded()), Default::default())
    }
}

// Leave space for the incoming edge even on a single large grid.
// Extra storage is bounded by 1/32 of available memory and 32 MiB.
fn tile_limit(visible: usize, multiple_scales: bool, available: Option<usize>) -> usize {
    if (!multiple_scales && visible < KEEP / 2) || !cfg!(target_pointer_width = "64") {
        return KEEP;
    }
    let extra = available.unwrap_or(0) / 32 / (SIDE as usize * SIDE as usize * 4);
    let target = visible.saturating_add(32).max(if multiple_scales {
        visible.saturating_mul(4).min(2 * KEEP)
    } else { KEEP });
    target.clamp(KEEP, KEEP + extra.min(2 * KEEP))
}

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
            quality: opts.effective_draft_quality(),
            smooth_bitmaps: opts.smooth_bitmaps,
        };
        self.0.lock().is_ok_and(|entries| entries.contains(&key))
    }

    pub(super) fn patch(
        &self,
        opts: &RenderOptions,
        [x0, y0, x1, y1]: [u32; 4],
        margin: u32,
        cancel: &AtomicBool,
        paint: impl Fn(&RenderOptions) -> Option<Pixmap> + Sync,
    ) -> Option<Pixmap> {
        let (w, h) = (x1.checked_sub(x0)?, y1.checked_sub(y0)?);
        let mut out = None;
        let stride = w as usize * 4;
        self.visit(
            opts,
            [x0, y0, x1, y1],
            margin,
            cancel,
            None,
            work_queue::Start::Parallel,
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn visit(
        &self,
        opts: &RenderOptions,
        [x0, y0, x1, y1]: [u32; 4],
        margin: u32,
        cancel: &AtomicBool,
        viewport: Option<[u32; 4]>,
        start: work_queue::Start,
        paint: impl Fn(&RenderOptions) -> Option<Pixmap> + Sync,
        mut ready: impl FnMut([u32; 2], &Pixmap, IntRect) -> Option<()>,
    ) -> Option<()> {
        let width = x1.checked_sub(x0)?;
        let height = y1.checked_sub(y0)?;
        // Only this rectangle is visited. The surrounding sheet provides the
        // pixel grid, and can include a reserve that is painted separately.
        if width == 0 || height == 0 || x1 > opts.width || y1 > opts.height
            || u64::from(width) * u64::from(height) > MAX_REQUEST_PIXELS
        {
            return None;
        }
        let v = opts.view;
        if v.stretch_y != 1.0
            || !v.zoom.is_finite()
            || v.zoom <= 0.0
            || [v.origin_x, v.origin_y]
                .iter()
                .any(|v| !v.is_finite() || v.abs() >= 16_000_000.0 || v.fract() != 0.0)
            || margin > 128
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
        let quality = opts.effective_draft_quality();
        // Protect tiles intersecting the entire visible viewport, not
        // just this request's holes. Reserve renders can fill spare cache
        // space but cannot push exact on-screen pixels out of it.
        let viewport = viewport.map(|[l, t, r, b]| {
            [
                i64::from(l) - origin[0],
                i64::from(t) - origin[1],
                i64::from(r) - origin[0],
                i64::from(b) - origin[1],
            ]
        });
        let protected = |key: &Key| {
            viewport.is_some_and(|[l, t, r, b]| {
                key.zoom == v.zoom.to_bits()
                    && key.margin == margin
                    && key.flags == flags
                    && key.quality == quality
                    && key.smooth_bitmaps == opts.smooth_bitmaps
                    && key.x < r
                    && key.x + SIDE > l
                    && key.y < b
                    && key.y + SIDE > t
            })
        };
        // Use identical input bounds for the scan converter no matter
        // which part of a tile the caller wants. The halo keeps clipping
        // and local effects away from its published edges.
        let xs = left.div_euclid(SIDE) * SIDE;
        let ys = top.div_euclid(SIDE) * SIDE;
        let columns = (right - xs + SIDE - 1) / SIDE;
        let rows = (bottom - ys + SIDE - 1) / SIDE;
        let jobs = usize::try_from(columns.checked_mul(rows)?).ok()?;
        let visible = viewport.is_some_and(|[l, t, r, b]| left < r && right > l && top < b && bottom > t);
        let order = tile_order(start, jobs, columns, [xs + origin[0], ys + origin[1]]);
        let key_at = |index: usize| {
            let i = order.get(index).copied().unwrap_or(index);
            Key {
                x: xs + (i as i64 % columns) * SIDE,
                y: ys + (i as i64 / columns) * SIDE,
                zoom: v.zoom.to_bits(),
                margin,
                flags,
                quality,
                smooth_bitmaps: opts.smooth_bitmaps,
            }
        };
        let limit = if let Some([l, t, r, b]) = viewport {
            let span = |a: i64, b: i64| (b - 1).div_euclid(SIDE) - a.div_euclid(SIDE) + 1;
            let count = usize::try_from(span(l, r) * span(t, b)).ok()?;
            let multiple = self.0.lock().ok()?.iter().any(|(k, _)| k.zoom != v.zoom.to_bits());
            let expanded = self.1.load(std::sync::atomic::Ordering::Relaxed);
            let available = if (expanded && count >= KEEP / 2) || (multiple && count > KEEP / 4) {
                super::image_cache::system_budget_recent().map(|(ram, commit, _)| ram.min(commit))
            } else {
                None
            };
            if expanded {
                tile_limit(count, multiple, available)
            } else {
                tile_limit(count.min(KEEP / 2), multiple, available).min(2 * KEEP)
            }
        } else {
            KEEP
        };
        // A cache hit may be the only work after a memory pressure change.
        // Trim before the fast return, preserving visible entries first.
        {
            let mut entries = self.0.lock().ok()?;
            while entries.len() > limit {
                let victim = entries.iter().rev().find(|(k, _)| !protected(k)).map(|(k, _)| *k);
                if let Some(k) = victim {
                    entries.pop(&k);
                } else {
                    entries.pop_lru();
                }
            }
        }
        let cached_tile = |key: &Key| {
            let hit = {
                let mut entries = self.0.lock().ok()?;
                entries.get_mut(key).map(|entry| {
                    if protected(key) {
                        entry.reserve = false;
                    }
                    Arc::clone(&entry.pixels)
                })
            };
            if hit.is_some() {
                log::trace!(target: "tracedraw::tile_cache", "hit x={} y={} scale={}", key.x, key.y, v.zoom);
            }
            Some(hit)
        };
        let placement = |key: &Key| {
            let (x, y) = (key.x, key.y);
            let (a, b) = (x.max(left), y.max(top));
            let clip = IntRect::from_xywh(
                (a - x) as i32,
                (b - y) as i32,
                (right.min(x + SIDE) - a) as u32,
                (bottom.min(y + SIDE) - b) as u32,
            )?;
            Some(([(a + origin[0]) as u32, (b + origin[1]) as u32], clip))
        };

        // A scan larger than the cache can replace every old tile before
        // reaching it. Publish resident visible tiles before admitting any
        // paints from this request. Hold one cached tile at a time.
        let reuse_first = (visible || viewport.is_none()) && !self.0.lock().ok()?.is_empty();
        let pending = if reuse_first {
            let mut pending = Vec::new();
            for i in 0..jobs {
                if super::is_cancelled(Some(cancel)) {
                    return None;
                }
                let key = key_at(i);
                let hit = if viewport.is_none() || protected(&key) {
                    cached_tile(&key)?
                } else {
                    None
                };
                if let Some(tile) = hit {
                    let (at, clip) = placement(&key)?;
                    if super::is_cancelled(Some(cancel)) {
                        return None;
                    }
                    ready(at, &tile, clip)?;
                } else {
                    pending.push(key);
                }
            }
            Some(pending)
        } else {
            None
        };
        let jobs = pending.as_ref().map_or(jobs, Vec::len);
        if jobs == 0 {
            return (!super::is_cancelled(Some(cancel))).then_some(());
        }
        // Leave SMT siblings available for the interface. Adjust the batch to free CPU slots.
        let workers = tile_workers(visible, jobs, work_queue::available());
        let side = SIDE as u32 + 2 * margin;
        let scratch = super::render_memory::surface_bytes(side, side)?
            .checked_mul(2)?;
        let (workers, _memory) = super::render_memory::reserve_band_batch(
            super::render_memory::surface_bytes(SIDE as u32, SIDE as u32)?, scratch, workers,
        )?;
        work_queue::run(jobs, workers, start, cancel, |i| {
            let key = match &pending {
                Some(pending) => *pending.get(i)?,
                None => key_at(i),
            };
            let (x, y) = (key.x, key.y);
            let tile = if let Some(hit) = cached_tile(&key)? {
                hit
            } else {
                log::trace!(target: "tracedraw::tile_cache", "miss x={x} y={y} scale={}", v.zoom);
                let mut tile = opts.clone();
                tile.width = SIDE as u32 + 2 * margin;
                tile.height = tile.width;
                tile.view.origin_x = f64::from(margin) - x as f64;
                tile.view.origin_y = f64::from(margin) - y as f64;
                let center =
                    IntRect::from_xywh(margin as i32, margin as i32, SIDE as u32, SIDE as u32)?;
                let painted = paint(&tile)?;
                let tile = Arc::new(if margin == 0 { painted } else { painted.clone_rect(center)? });
                let mut entries = self.0.lock().ok()?;
                // A finished tile remains valid for this prepared page even
                // if the camera moved. Never evict newer work for it.
                if super::is_cancelled(Some(cancel)) {
                    if entries.len() < limit && !entries.contains(&key) {
                        entries.put(key, Tile { pixels: tile, reserve: true });
                    }
                    return None;
                }
                let reserve = viewport.is_some() && !protected(&key);
                // A concurrent worker may already have installed this key.
                if !entries.contains(&key) {
                    while entries.len() >= limit {
                        let victim = entries.iter().rev()
                            .find(|(k, t)| t.reserve && !protected(k)).map(|(k, _)| *k);
                        if let Some(k) = victim {
                            entries.pop(&k);
                        } else {
                            let outside = entries.iter().rev()
                                .find(|(k, _)| (!reserve || k.zoom == key.zoom) && !protected(k))
                                .map(|(k, _)| *k);
                            if let Some(k) = outside {
                                entries.pop(&k);
                            } else if reserve {
                                break;
                            } else {
                                entries.pop_lru();
                            }
                        }
                    }
                    if entries.len() < limit {
                        entries.put(key, Tile { pixels: Arc::clone(&tile), reserve });
                    }
                }
                tile
            };
            let (at, clip) = placement(&key)?;
            if super::is_cancelled(Some(cancel)) {
                return None;
            }
            Some((at, tile, clip))
        }, |(at, tile, clip)| ready(at, &tile, clip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_cache_growth_tracks_visible_tiles_and_free_memory() {
        assert_eq!(tile_limit(24, true, None), KEEP);
        assert_eq!(tile_limit(24, false, Some(usize::MAX)), KEEP);
        assert_eq!(tile_limit(12, true, Some(usize::MAX)), KEEP);
        if cfg!(target_pointer_width = "64") {
            assert_eq!(tile_limit(24, true, Some(128 << 20)), 80);
            assert_eq!(tile_limit(24, true, Some(512 << 20)), 96);
            assert_eq!(tile_limit(200, true, Some(usize::MAX)), 192);
        }
    }

    #[test]
    fn a_reserve_does_not_flush_the_previous_scale() {
        let cache = Cache::default();
        let mut opts = sheet(KEEP + 1);
        let cancel = AtomicBool::new(false);
        let side = SIDE as u32;
        let viewport = [0, 0, side, side];
        cache.visit(&opts, [0, 0, side * KEEP as u32, side], 0, &cancel, None,
            work_queue::Start::Parallel, paint, |_, _, _| Some(())).unwrap();
        let old = opts.clone();
        opts.view.zoom *= 2.0;
        cache.visit(&opts, [side, 0, 2 * side, side], 0, &cancel, Some(viewport),
            work_queue::Start::Parallel, paint, |_, _, _| Some(())).unwrap();
        assert!(cache.contains_at(&old, [0, 0], 0));
        assert!(!cache.contains_at(&opts, [side, 0], 0));
        cache.visit(&opts, viewport, 0, &cancel, Some(viewport),
            work_queue::Start::Parallel, paint, |_, _, _| Some(())).unwrap();
        assert!(cache.contains_at(&opts, [0, 0], 0));
        assert_eq!(cache.0.lock().unwrap().len(), KEEP);
    }

    #[test]
    fn zoom_parallel_start_depends_on_the_visible_part_of_the_first_patch() {
        use work_queue::Start;
        let view = [69, 69, 1448, 729];
        assert!(matches!(zoom_start(Some(view), view), Start::Parallel));
        for patch in [None, Some([69, 69, 1448, 100]), Some([1300, 0, 3500, 2000]),
            Some([1448, 0, 3500, 2000]), Some([10, 10, 0, 0])] {
            assert!(matches!(zoom_start(patch, view), Start::FirstInline));
        }
    }

    fn sheet(tiles: usize) -> RenderOptions {
        let side = SIDE as u32;
        RenderOptions {
            width: tiles as u32 * side,
            height: side,
            view: super::super::ViewTransform {
                zoom: 1.0,
                origin_x: 0.0,
                origin_y: 0.0,
                stretch_y: 1.0,
            },
            ..Default::default()
        }
    }

    fn paint(opts: &RenderOptions) -> Option<Pixmap> {
        Pixmap::new(opts.width, opts.height)
    }

    #[test]
    fn camera_cancel_keeps_completed_pixels_without_publishing_the_old_view() {
        let opts = sheet(1);
        let cache = Cache::default();
        let cancel = AtomicBool::new(false);
        let viewport = [0, 0, opts.width, opts.height];
        let result = cache.visit(&opts, viewport, 0, &cancel, Some(viewport),
            work_queue::Start::Parallel, |tile| {
                let image = paint(tile)?;
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                Some(image)
            }, |_, _, _| panic!("cancelled view was published"));
        assert!(result.is_none());
        cancel.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut hits = 0;
        cache.visit(&opts, viewport, 0, &cancel, Some(viewport),
            work_queue::Start::Parallel, |_| panic!("duplicate paint"),
            |_, _, _| { hits += 1; Some(()) }).unwrap();
        assert_eq!(hits, 1);
    }

    #[test]
    fn speculative_work_stays_below_the_free_worker_count() {
        for free in 1..=16 {
            for jobs in 1..=128 {
                let warm = tile_workers(false, jobs, free);
                assert!((1..=3).contains(&warm));
                assert!(warm <= (free / 3).max(1));
                assert!(tile_workers(true, jobs, free) <= free);
            }
        }
    }

    #[test]
    fn a_four_k_view_streams_tiles_even_when_its_sheet_exceeds_the_request_budget() {
        let opts = RenderOptions { width: 4029, height: 2349, ..sheet(1) };
        let viewport = [94, 94, 3935, 2255];
        let cache = Cache::default();
        let cancel = AtomicBool::new(false);
        let mut delivered = 0;
        let mut first = None;
        cache.visit(
            &opts, viewport, 8, &cancel, Some(viewport), work_queue::Start::FirstInline,
            paint,
            |at, tile, clip| {
                if first.is_none() {
                    first = Some((at, clip));
                }
                assert_eq!(tile.width(), SIDE as u32);
                assert_eq!(tile.height(), SIDE as u32);
                delivered += u64::from(clip.width()) * u64::from(clip.height());
                Some(())
            },
        ).unwrap();
        assert_eq!(first, Some(([94, 94], IntRect::from_xywh(94, 94, 162, 162).unwrap())));
        assert_eq!(delivered, 3841 * 2161);
        assert_eq!(cache.0.lock().unwrap().len(), KEEP);

        assert!(cache.visit(
            &opts, [0, 0, opts.width, opts.height], 8, &cancel, None,
            work_queue::Start::Parallel, |_| panic!("oversized request was painted"),
            |_, _, _| panic!("oversized request delivered a tile"),
        ).is_none());
    }

    #[test]
    fn a_view_larger_than_the_cache_publishes_all_resident_tiles_before_painting() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = Cache::default();
        let opts = sheet(KEEP + 4);
        let viewport = [0, 0, opts.width, opts.height];
        let cancel = AtomicBool::new(false);
        cache
            .visit(
                &opts, viewport, 0, &cancel, Some(viewport), work_queue::Start::Parallel,
                paint, |_, _, _| Some(()),
            )
            .unwrap();
        assert_eq!(cache.0.lock().unwrap().len(), KEEP);

        let delivered = AtomicUsize::new(0);
        let painted = AtomicUsize::new(0);
        let mut positions = Vec::new();
        cache
            .visit(
                &opts, viewport, 0, &cancel, Some(viewport), work_queue::Start::Parallel,
                |tile| {
                    assert!(delivered.load(Ordering::Relaxed) >= KEEP);
                    painted.fetch_add(1, Ordering::Relaxed);
                    paint(tile)
                },
                |[x, y], _, _| {
                    assert_eq!(y, 0);
                    positions.push(x);
                    delivered.fetch_add(1, Ordering::Relaxed);
                    Some(())
                },
            )
            .unwrap();
        assert_eq!(painted.load(Ordering::Relaxed), 4);
        positions.sort_unstable();
        let expected: Vec<_> = (0..opts.width).step_by(SIDE as usize).collect();
        assert_eq!(positions, expected);
        assert_eq!(cache.0.lock().unwrap().len(), KEEP);
    }

    #[test]
    fn cancelling_during_cache_hits_does_not_start_any_paints() {
        use std::sync::atomic::Ordering;

        let cache = Cache::default();
        let opts = sheet(KEEP + 1);
        let viewport = [0, 0, opts.width, opts.height];
        let cancel = AtomicBool::new(false);
        cache
            .visit(
                &opts, viewport, 0, &cancel, Some(viewport), work_queue::Start::Parallel,
                paint, |_, _, _| Some(()),
            )
            .unwrap();

        let mut delivered = 0;
        assert!(cache
            .visit(
                &opts, viewport, 0, &cancel, Some(viewport), work_queue::Start::Parallel,
                |_| panic!("a cache hit should be delivered before any paint"),
                |_, _, _| {
                    delivered += 1;
                    cancel.store(true, Ordering::Relaxed);
                    Some(())
                },
            )
            .is_none());
        assert_eq!(delivered, 1);
        assert_eq!(cache.0.lock().unwrap().len(), KEEP);
    }

    #[test]
    fn reserve_churn_does_not_evict_a_visible_tile() {
        let cache = Cache::default();
        let opts = sheet(KEEP + 4);
        let cancel = AtomicBool::new(false);
        let viewport = [0, 0, SIDE as u32, opts.height];
        cache
            .visit(&opts, viewport, 0, &cancel, Some(viewport), work_queue::Start::Parallel, paint, |_, _, _| {
                Some(())
            })
            .unwrap();
        // Move the target without moving the document tile. The pin must
        // follow the tile on the exact grid, not the old target rectangle.
        let mut opts = opts;
        opts.view.origin_x = 64.0;
        opts.width += 64;
        let viewport = [64, 0, viewport[2] + 64, opts.height];
        cache
            .visit(
                &opts,
                [viewport[2], 0, opts.width, opts.height],
                0,
                &cancel,
                Some(viewport),
                work_queue::Start::Parallel,
                paint,
                |_, _, _| Some(()),
            )
            .unwrap();
        let mut delivered = false;
        cache
            .visit(
                &opts,
                viewport,
                0,
                &cancel,
                Some(viewport),
                work_queue::Start::Parallel,
                |_| panic!("visible tile should not need another paint"),
                |at, _, _| {
                    assert_eq!(at, [viewport[0], viewport[1]]);
                    delivered = true;
                    Some(())
                },
            )
            .unwrap();
        assert!(delivered);
        assert_eq!(cache.0.lock().unwrap().len(), KEEP);
    }

    #[test]
    fn a_full_visible_cache_still_delivers_reserve_without_caching_it() {
        let cache = Cache::default();
        let opts = sheet(KEEP + 1);
        let cancel = AtomicBool::new(false);
        let viewport = [0, 0, opts.width - SIDE as u32, opts.height];
        cache
            .visit(&opts, viewport, 0, &cancel, Some(viewport), work_queue::Start::Parallel, paint, |_, _, _| {
                Some(())
            })
            .unwrap();
        let mut delivered = false;
        cache
            .visit(
                &opts,
                [viewport[2], 0, opts.width, opts.height],
                0,
                &cancel,
                Some(viewport),
                work_queue::Start::Parallel,
                paint,
                |_, _, _| {
                    delivered = true;
                    Some(())
                },
            )
            .unwrap();
        assert!(delivered);
        assert!(cache.contains_at(&opts, [0, 0], 0));
        assert!(cache.contains_at(&opts, [viewport[2] - 1, 0], 0));
        assert!(!cache.contains_at(&opts, [viewport[2], 0], 0));
    }
}


#[cfg(test)]
mod priority_tests {
    use super::*;
    #[test]
    fn cursor_first_keeps_every_tile_once() {
        let mut order = tile_order(work_queue::Start::Near([510, 270]), 12, 4, [-10, 0]);
        assert_eq!(order[0], 6);
        order.sort_unstable();
        assert_eq!(order, (0..12).collect::<Vec<_>>());
    }
    #[test]
    fn viewport_parallelism_is_bounded() {
        assert_eq!(tile_workers(false, 128, 16), 3);
        assert_eq!(tile_workers(false, 24, 2), 1);
        assert_eq!(tile_workers(true, 3, 4), 2);
        assert_eq!(tile_limit(135, false, None), KEEP);
        if cfg!(target_pointer_width = "64") {
            assert_eq!(tile_limit(135, false, Some(1 << 30)), 167);
        }
        assert_eq!(tile_workers(true, 128, 1), 1);
        assert_eq!(tile_workers(true, 128, 8), 7);
        assert_eq!(tile_workers(true, 128, 16), 12);
        assert_eq!(tile_workers(true, 4, 8), 2);
        assert_eq!(tile_workers(true, 12, 8), 6);
        assert_eq!(tile_workers(true, 24, 8), 7);
        assert_eq!(tile_workers(false, 24, 8), 2);
    }
}
