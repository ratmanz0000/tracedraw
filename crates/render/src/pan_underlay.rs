//! Exact-scale tiles of a static, simple bottom stack.

use super::{Document, Fill, PageId, PaintLayer, Pixmap, RenderOptions, Shape, ShapeKind};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, atomic::AtomicBool};
use tracedraw_core::live::{Effect, MergeMode};

const SIDE: i64 = 256;
const TILE_LIMIT: usize = 128;
const BYTE_LIMIT: usize = 32 * 1024 * 1024;
type TileKey = (i64, i64, u32, u32);
type Mode = (u64, bool, bool, bool, bool);

#[derive(Default)]
struct Tiles {
    mode: Option<Mode>,
    entries: VecDeque<(TileKey, Arc<Pixmap>)>,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct Cache {
    prefix: OnceLock<Vec<(usize, usize)>>,
    tiles: Mutex<Tiles>,
}

fn simple(shape: &Shape) -> bool {
    let [a, b, c, d, x, y] = shape.transform.as_coeffs();
    b == 0.0
        && c == 0.0
        && a > 0.0
        && d > 0.0
        && [a, d, x, y].iter().all(|v| v.is_finite())
        && shape.shadow.is_none()
        && shape.raster_fx.is_none()
        && shape.stroke.is_none()
        && shape.extra_strokes.is_empty()
        && shape.extra_fills.is_empty()
        && shape.spline.is_none()
        && !shape.bitmap_alpha_fill
        && shape.opacity_mask.is_none()
        && shape.group_look.is_none()
}

fn filter(shape: &Shape) -> bool {
    simple(shape)
        && matches!(
            shape.kind,
            ShapeKind::Rect {
                radius: 0.0,
                corners: None,
                ..
            }
        )
        && matches!(shape.fill, Fill::Solid(_))
        && (shape.opacity < 1.0 || !shape.effects.is_empty())
        && shape.effects.iter().all(|effect| {
            matches!(
                effect,
                Effect::Transparency {
                    mask: Fill::Solid(_),
                    merge: MergeMode::Normal | MergeMode::Multiply,
                    ..
                }
            )
        })
}

impl Cache {
    #[allow(clippy::too_many_arguments)]
    fn picture(
        &self,
        doc: &Document,
        page: PageId,
        opts: &RenderOptions,
        prefix: &[&Shape],
        cancel: &AtomicBool,
        mode: Mode,
        key: TileKey,
    ) -> Option<Arc<Pixmap>> {
        {
            let mut tiles = self.tiles.lock().ok()?;
            if tiles.mode != Some(mode) {
                *tiles = Tiles {
                    mode: Some(mode),
                    ..Tiles::default()
                };
            }
            if let Some(entry) = tiles
                .entries
                .iter()
                .position(|(k, _)| *k == key)
                .and_then(|i| tiles.entries.remove(i))
            {
                let tile = Arc::clone(&entry.1);
                tiles.entries.push_back(entry);
                return Some(tile);
            }
        }
        let tile = Arc::new(super::render_page_whole_seeded(
            doc,
            page,
            opts,
            Some(cancel),
            None,
            Some(prefix),
            None,
            None,
            super::PaintSurface::New,
            mode.3,
            None,
        )?);
        let mut tiles = self.tiles.lock().ok()?;
        let bytes = tile.data().len();
        if tiles.mode == Some(mode) && bytes <= BYTE_LIMIT {
            while tiles.entries.len() >= TILE_LIMIT || tiles.bytes + bytes > BYTE_LIMIT {
                let (_, old) = tiles.entries.pop_front()?;
                tiles.bytes -= old.data().len();
            }
            tiles.bytes += bytes;
            tiles.entries.push_back((key, Arc::clone(&tile)));
        }
        Some(tile)
    }

    pub(super) fn prefix<'a>(&self, layers: &'a [PaintLayer<'_>]) -> Vec<&'a Shape> {
        self.prefix
            .get_or_init(|| {
                let visible = layers
                    .iter()
                    .enumerate()
                    .filter(|(_, layer)| layer.visible)
                    .flat_map(|(l, layer)| {
                        layer
                            .shapes
                            .iter()
                            .enumerate()
                            .filter(|(_, shape)| shape.visible)
                            .map(move |(i, shape)| ((l, i), shape))
                    });
                let mut positions = Vec::new();
                for (pos, shape) in visible.take(8) {
                    let eligible = if positions.is_empty() {
                        simple(shape)
                            && shape.effects.is_empty()
                            && matches!(shape.kind, ShapeKind::Bitmap { width_px, height_px, .. }
                            if u64::from(width_px) * u64::from(height_px) >= 1_000_000)
                    } else {
                        filter(shape)
                    };
                    if !eligible {
                        break;
                    }
                    positions.push(pos);
                }
                positions
            })
            .iter()
            .filter_map(|&(l, i)| layers.get(l)?.shapes.get(i))
            .collect()
    }

    pub(super) fn seed(
        &self,
        doc: &Document,
        page: PageId,
        opts: &RenderOptions,
        prefix: &[&Shape],
        cancel: &AtomicBool,
        fixed_bitmap_sampling: bool,
    ) -> Option<Pixmap> {
        let view = opts.view;
        if opts.draft
            || opts.wireframe
            || opts.simulate_overprints
            || opts.focus.is_some()
            || opts.preview.is_some()
            || view.stretch_y != 1.0
            || !view.zoom.is_finite()
            || view.zoom <= 0.0
            || ![-view.origin_x, -view.origin_y]
                .iter()
                .all(|v| v.abs() < 16_000_000.0 && v.fract() == 0.0)
        {
            return None;
        }
        let bg = &doc.page(page).ok()?.background;
        if !matches!(bg, None | Some(Fill::None | Fill::Solid(_))) {
            return None;
        }
        let mode = (view.zoom.to_bits(), opts.anti_alias, opts.complex_effects, fixed_bitmap_sampling, opts.paper);
        let [x, y] = [-view.origin_x as i64, -view.origin_y as i64];
        // A different clip origin can change bilinear rounding by a byte.
        // Share across different rectangles only for exact dyadic sampling.
        // At arbitrary scales reuse the exact raster rectangle instead.
        if !grid_compatible(prefix, view.zoom) {
            return self
                .picture(
                    doc,
                    page,
                    opts,
                    prefix,
                    cancel,
                    mode,
                    (x, y, opts.width, opts.height),
                )
                .map(|tile| (*tile).clone());
        }
        let [right, bottom] = [x + i64::from(opts.width), y + i64::from(opts.height)];
        let mut seed = Pixmap::new(opts.width, opts.height)?;
        for ty in (y.div_euclid(SIDE) * SIDE..bottom).step_by(SIDE as usize) {
            for tx in (x.div_euclid(SIDE) * SIDE..right).step_by(SIDE as usize) {
                if super::is_cancelled(Some(cancel)) {
                    return None;
                }
                let mut tile_opts = opts.clone();
                tile_opts.width = SIDE as u32;
                tile_opts.height = SIDE as u32;
                tile_opts.view.origin_x = -tx as f64;
                tile_opts.view.origin_y = -ty as f64;
                let tile = self.picture(
                    doc,
                    page,
                    &tile_opts,
                    prefix,
                    cancel,
                    mode,
                    (tx, ty, SIDE as u32, SIDE as u32),
                )?;
                let left = x.max(tx);
                let bytes = (right.min(tx + SIDE) - left) as usize * 4;
                for row in y.max(ty)..bottom.min(ty + SIDE) {
                    let source = ((row - ty) * SIDE + left - tx) as usize * 4;
                    let target = ((row - y) * i64::from(opts.width) + left - x) as usize * 4;
                    seed.data_mut()
                        .get_mut(target..target + bytes)?
                        .copy_from_slice(tile.data().get(source..source + bytes)?);
                }
            }
        }
        Some(seed)
    }
}

fn grid_compatible(prefix: &[&Shape], zoom: f64) -> bool {
    let aligned = |v: f64| v.abs() < 262_144.0 && v.fract() == 0.0;
    let dyadic = |v: f64| [1.0, 2.0, 4.0, 8.0, 16.0].contains(&v);
    prefix.iter().all(|shape| {
        let (rect, sizes) = match shape.kind {
            ShapeKind::Bitmap {
                rect,
                width_px,
                height_px,
                ..
            } => (rect, Some((width_px, height_px))),
            ShapeKind::Rect { rect, .. } => (rect, None),
            _ => return false,
        };
        let rect = shape.transform.transform_rect_bbox(rect);
        [rect.x0, rect.y0, rect.x1, rect.y1]
            .iter()
            .all(|v| aligned(*v * zoom))
            && sizes.is_none_or(|(w, h)| {
                dyadic(rect.width() * zoom / f64::from(w))
                    && dyadic(rect.height() * zoom / f64::from(h))
            })
    })
}
