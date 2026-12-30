use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tracedraw_core::geometry::Rect as PageRect;

type Bounds = [u32; 4];

/// Keep the remainder of the leading world tile. The stable renderer
/// already paints that tile in full before clipping it to the request.
/// Never ask for an extra row/column or exceed the existing pixel budget.
fn world_window(bounds: Bounds, size: [u32; 2], origin: [f64; 2], lead: egui::Vec2) -> Bounds {
    const SIDE: i64 = 256; // tracedraw_render::stable_pan::SIDE
    let mut out = bounds;
    for (axis, d) in [lead.x, lead.y].into_iter().enumerate() {
        let o = origin[axis];
        if !o.is_finite() || o.fract() != 0. || o.abs() >= 16_000_000. {
            return bounds;
        }
        if d == 0. { continue; }
        let i = if d > 0. { axis + 2 } else { axis };
        let edge = i64::from(bounds[i]) - o as i64;
        let extra = if d > 0. { (-edge).rem_euclid(SIDE) } else { -edge.rem_euclid(SIDE) };
        out[i] = (i64::from(bounds[i]) + extra).clamp(0, i64::from(size[axis])) as u32;
    }
    let area = u64::from(out[2] - out[0]) * u64::from(out[3] - out[1]);
    if area > PAN_PATCH_PIXELS as u64 { bounds } else { out }
}

/// Coalesce only contiguous bands with identical spans. This restores
/// parallel tile batches across seams between old document fragments.
/// Never bridge a retained pixel or overlap two paint requests.
fn schedule_bands(holes: &mut Vec<Bounds>, direction: egui::Vec2) {
    if holes.len() < 2 { return; }
    for axis in [0usize, 1, 0] {
        let other = 1 - axis;
        holes.sort_unstable_by_key(|h| (h[other], h[other + 2], h[axis]));
        let mut count = 0usize;
        for i in 0..holes.len() {
            let h = holes[i];
            if count > 0 {
                let last = &mut holes[count - 1];
                if last[other] == h[other] && last[other + 2] == h[other + 2]
                    && last[axis + 2] == h[axis]
                {
                    last[axis + 2] = h[axis + 2];
                    continue;
                }
            }
            holes[count] = h;
            count += 1;
        }
        holes.truncate(count);
    }
    // The leading edge survives a camera move longest.
    let score = |h: &Bounds| direction.x * (h[0] as f32 + h[2] as f32)
        + direction.y * (h[1] as f32 + h[3] as f32);
    holes.sort_unstable_by(|a, b| score(b).total_cmp(&score(a)));
}

type ReadyTile = (Bounds, Arc<ColorImage>);

/// Only adjacent rectangles drained from this job in this frame qualify.
/// Never wait for another tile or turn an empty corner into a covered pixel.
/// A failed allocation or an oversized strip leaves the input tiles intact.
pub(super) fn join_ready(batch: Vec<ReadyTile>, side: usize) -> Vec<ReadyTile> {
    if batch.len() < 2 { return batch; }
    let mut strips: Vec<_> = batch.iter().map(|p| p.0).collect();
    schedule_bands(&mut strips, egui::Vec2::ZERO);
    if strips.len() == batch.len() { return batch; }
    let mut out = Vec::with_capacity(strips.len());
    for bounds @ [l, t, r, b] in strips {
        let size = [(r-l) as usize, (b-t) as usize];
        let inside = |p: &&ReadyTile| {
            let [x,y,u,v] = p.0;
            x >= l && y >= t && u <= r && v <= b
        };
        let mut group = batch.iter().filter(inside);
        let Some(first) = group.next() else { return batch };
        if first.0 == bounds {
            out.push(first.clone());
            continue;
        }
        if size[0].max(size[1]) > side { return batch; }
        let Some(mut image) = transparent_picture(size) else { return batch };
        for &([x,y,u,v], ref pixels) in std::iter::once(first).chain(group) {
            if copy_rect(pixels, [0,0], &mut image, [x-l,y-t,u-l,v-t]).is_none() {
                return batch;
            }
        }
        out.push((bounds, Arc::new(image)));
    }
    out
}

#[derive(Default)]
struct CoverageScratch {
    next: Vec<Bounds>,
    used: Vec<Bounds>,
}

/// Recycle both buffers for all pieces of one coverage pass.
fn subtract<'a>(holes: &mut Vec<Bounds>, cut: Bounds, scratch: &'a mut CoverageScratch) -> &'a [Bounds] {
    let CoverageScratch { next, used } = scratch;
    next.clear();
    used.clear();
    if !holes.iter().any(|&h| intersect_pan_bounds(h, cut).is_some()) {
        return used;
    }
    for hole @ [x, y, r, b] in holes.drain(..) {
        if let Some(hit @ [l, t, right, bottom]) = intersect_pan_bounds(hole, cut) {
            used.push(hit);
            next.extend(
                [
                    [x, y, r, t],
                    [x, bottom, r, b],
                    [x, t, l, bottom],
                    [right, t, r, bottom],
                ]
                .into_iter()
                .filter(|[x, y, r, b]| x < r && y < b),
            );
        } else {
            next.push(hole);
        }
    }
    std::mem::swap(holes, next);
    used
}

// No pixmap or GL texture is allocated for the extended box. Integer translation
// preserves the world tile keys, including when moving left or up.
struct SecondStepBands {
    shift: [u32; 2],
    size: [u32; 2],
    protected: Bounds,
    strips: Vec<Bounds>,
}

/// At most two disjoint strips, bounded together by second_step_bands.
/// Their positions are relative to the extended grid, not the viewport.
pub(super) struct Reserve {
    shift: [u32; 2],
    size: [u32; 2],
    step: egui::Vec2,
    parts: Vec<(Bounds, ColorImage)>,
}

impl SecondStepBands {
    #[allow(clippy::too_many_arguments)]
    fn render(
        &self, doc: &Document, page: PageId, opts: &RenderOptions,
        prepared: Option<&tracedraw_render::ProgressivePage>, lut: Option<&ProofLut>,
        cancel: &AtomicBool, step: egui::Vec2,
    ) -> Option<Reserve> {
        let mut extended = opts.clone();
        [extended.width, extended.height] = self.size;
        extended.view.origin_x += f64::from(self.shift[0]);
        extended.view.origin_y += f64::from(self.shift[1]);
        // Accumulate on the worker. Never pass partially filled or cancelled
        // strips to the compositor, or touch egui from a render worker.
        let mut parts = Vec::with_capacity(self.strips.len());
        tracedraw_render::visit_pan_reserve(
            doc, page, &extended, &self.strips, cancel, prepared, self.protected,
            |[x, y], tile, clip| {
                let right = x.checked_add(clip.width())?;
                let bottom = y.checked_add(clip.height())?;
                let bounds @ [l, t, r, b] = *self.strips.iter().find(|&&[l, t, r, b]| {
                    x >= l && y >= t && right <= r && bottom <= b
                })?;
                if cancel.load(Ordering::Relaxed) { return None; }
                if !parts.iter().any(|(at, _)| *at == bounds) {
                    let image = transparent_picture([(r - l) as usize, (b - t) as usize])?;
                    parts.push((bounds, image));
                }
                let (_, image) = parts.iter_mut().find(|(at, _)| *at == bounds)?;
                for row in 0..clip.height() as usize {
                    let src = (clip.y() as usize + row) * tile.width() as usize + clip.x() as usize;
                    let dst = ((y - t) as usize + row) * (r - l) as usize + (x - l) as usize;
                    let len = clip.width() as usize;
                    let out = image.pixels_mut().get_mut(dst..dst + len)?;
                    if let Some(lut) = lut {
                        for (pixel, p) in out.iter_mut().zip(tile.pixels().get(src..src + len)?) {
                            *pixel = lut.pixel(p.red(), p.green(), p.blue(), p.alpha());
                        }
                    } else {
                        bytemuck::cast_slice_mut(out).copy_from_slice(tile.data().get(src * 4..(src + len) * 4)?);
                    }
                }
                Some(())
            },
        )?;
        (!cancel.load(Ordering::Relaxed) && parts.len() == self.strips.len()).then_some(
            Reserve { shift: self.shift, size: self.size, step, parts },
        )
    }
}

fn second_step_bands(
    visible: Bounds, exact: Bounds, size: [u32; 2], step: egui::Vec2,
) -> Option<SecondStepBands> {
    const MAX_EXTRA: u32 = 384;
    const MAX_PIXELS: u64 = 2 * 1024 * 1024;
    if intersect_pan_bounds(visible, exact) != Some(visible)
        || exact[2] > size[0] || exact[3] > size[1]
        || !step.is_finite() || step == egui::Vec2::ZERO
    {
        return None;
    }
    let mut target = visible;
    let mut protected = exact;
    let mut extended = size;
    let mut shift = [0; 2];
    let mut inside = [0u32; 2];
    let mut extra = [0u32; 2];
    let span = [visible[2] - visible[0], visible[3] - visible[1]];
    for (axis, d) in [step.x, step.y].into_iter().enumerate() {
        let end = axis + 2;
        let covered = if d < 0. {
            visible[axis] - exact[axis]
        } else {
            exact[end] - visible[end]
        };
        // Keep the trailing edge inside the current rectangle, even on a jump.
        let distance = ((PanMotion::RESERVE_STEPS * d.abs()).ceil() as u32).min(span[axis] / 2);
        inside[axis] = distance.min(covered);
        extra[axis] = distance.saturating_sub(covered).min(MAX_EXTRA);
    }
    // Count the shared corner only once when painting. Use the conservative
    // sum for sizing so that a fast diagonal never loses both bands at once.
    let demand = u64::from(extra[0]) * u64::from(span[1])
        + u64::from(extra[1]) * u64::from(span[0]);
    if demand == 0 { return None; }
    for (axis, d) in [step.x, step.y].into_iter().enumerate() {
        let end = axis + 2;
        let add = if demand > MAX_PIXELS {
            (u64::from(extra[axis]) * MAX_PIXELS / demand) as u32
        } else {
            extra[axis]
        };
        let distance = inside[axis] + add;
        if d < 0. {
            shift[axis] = distance.saturating_sub(visible[axis]);
            protected[axis] = exact[axis].checked_add(shift[axis])?;
            protected[end] = exact[end].checked_add(shift[axis])?;
            extended[axis] = size[axis].checked_add(shift[axis])?;
            target[axis] = visible[axis].saturating_sub(distance);
            target[end] = visible[end] - distance + shift[axis];
        } else {
            target[axis] = visible[axis].checked_add(distance)?;
            target[end] = visible[end].checked_add(distance)?;
            extended[axis] = size[axis].max(target[end]);
        }
    }
    let mut strips = vec![target];
    subtract(&mut strips, protected, &mut CoverageScratch::default());
    let pixels = strips.iter().try_fold(0u64, |sum, &[l, t, r, b]| {
        sum.checked_add(u64::from(r - l) * u64::from(b - t))
    })?;
    if pixels == 0 || pixels > MAX_PIXELS { return None; }
    strips.sort_unstable_by_key(|s| std::cmp::Reverse(u64::from(s[2] - s[0]) * u64::from(s[3] - s[1])));
    Some(SecondStepBands { shift, size: extended, protected, strips })
}

fn placement(piece: &PanPiece, key: &Key, view: ViewTransform) -> Option<[i64; 2]> {
    if piece.key.zoom != key.zoom || !piece.key.same_but_view(key, true) {
        return None;
    }
    let x = view.origin_x + piece.area.x0 * view.zoom;
    let y = view.origin_y - piece.area.y1 * view.zoom;
    let [w, h] = piece.pixels.resolution();
    let aligned = |a: f64, b: f64| (a - b).abs() < 0.001;
    (aligned(x, x.round())
        && aligned(y, y.round())
        && aligned(piece.area.width() * view.zoom, w as f64)
        && aligned(piece.area.height() * view.zoom, h as f64))
    .then(|| [x.round() as i64, y.round() as i64])
}

#[derive(Debug)]
pub(super) struct CopyRect {
    pixels: Arc<ColorImage>,
    src: [usize; 2],
    dst: Bounds,
}

fn copy_rect(
    src: &ColorImage,
    [x, y]: [usize; 2],
    target: &mut ColorImage,
    dst: Bounds,
) -> Option<()> {
    let [l, t, r, b] = dst.map(|v| v as usize);
    if l >= r
        || t >= b
        || r > target.resolution()[0]
        || b > target.resolution()[1]
        || x.checked_add(r - l)? > src.resolution()[0]
        || y.checked_add(b - t)? > src.resolution()[1]
    {
        return None;
    }
    for row in 0..b - t {
        let i = (y + row) * src.resolution()[0] + x;
        let j = (t + row) * target.resolution()[0] + l;
        target
            .pixels_mut()
            .get_mut(j..j + r - l)?
            .copy_from_slice(src.pixels().get(i..i + r - l)?);
    }
    Some(())
}

/// A narrow pan reuses the resident pieces without assembling the whole
/// viewport. Keep enough data to recover dropped previews or a full image.
#[derive(Debug)]
pub(super) enum Viewport {
    Full(ColorImage),
    Parts { size: [usize; 2], tiles: Vec<CopyRect> },
}

impl From<ColorImage> for Viewport {
    fn from(image: ColorImage) -> Self {
        Self::Full(image)
    }
}

impl Viewport {
    pub(super) fn resolution(&self) -> [usize; 2] {
        match self {
            Self::Full(image) => image.resolution(),
            Self::Parts { size, .. } => *size,
        }
    }

    // Whole worker tiles can be bound directly. The retained viewport
    // is still the authoritative source for clipped or dropped patches.
    fn shared_patch(&self, bounds: Bounds) -> Option<Arc<ColorImage>> {
        let Self::Parts { tiles, .. } = self else { return None };
        let [x, y, r, b] = bounds;
        let size = [r.checked_sub(x)? as usize, b.checked_sub(y)? as usize];
        tiles.iter().find(|p| p.dst == bounds && p.src == [0, 0]
            && p.pixels.resolution() == size).map(|p| p.pixels.clone())
    }

    fn crop(&self, bounds: Bounds) -> Option<ColorImage> {
        let (size, tiles) = match self {
            Self::Full(image) => return crop_pan_viewport(image, bounds),
            Self::Parts { size, tiles } => (size, tiles),
        };
        let [l, t, r, b] = bounds;
        if r as usize > size[0] || b as usize > size[1] || l >= r || t >= b {
            return None;
        }
        // Stage only the disjoint spans first. A 4K pan often needs a large
        // replacement strip. Append its rows once instead of clearing several
        // MiB of transparent pixels just to overwrite all of them on the UI.
        let mut spans = Vec::new();
        let mut edges = Vec::new();
        let mut scratch = CoverageScratch::default();
        let mut holes = vec![bounds];
        for tile in tiles {
            if holes.is_empty() { break; }
            if intersect_pan_bounds(tile.dst, bounds).is_none() { continue; }
            for &[x, y, right, bottom] in subtract(&mut holes, tile.dst, &mut scratch) {
                let [stride, height] = tile.pixels.resolution();
                let sx = tile.src[0].checked_add((x - tile.dst[0]) as usize)?;
                let sy = tile.src[1].checked_add((y - tile.dst[1]) as usize)?;
                let width = (right - x) as usize;
                if sx.checked_add(width)? > stride || sy.checked_add((bottom - y) as usize)? > height {
                    return None;
                }
                spans.push((x, y, bottom, tile.pixels.pixels(), sy * stride + sx, stride, width));
                edges.extend([y, bottom]);
            }
        }
        if !holes.is_empty() { return None; }
        let size = [(r - l) as usize, (b - t) as usize];
        let mut pixels = display_pixels(size)?;
        edges.sort_unstable();
        edges.dedup();
        spans.sort_unstable_by_key(|s| s.0);
        let mut active = Vec::new();
        for pair in edges.windows(2) {
            let top = pair[0];
            active.clear();
            for &(_, y, bottom, data, start, stride, width) in &spans {
                if y <= top && top < bottom {
                    active.push((data, start + (top-y) as usize * stride, stride, width));
                }
            }
            for row in 0..(pair[1] - top) as usize {
                for &(data, start, stride, width) in &active {
                    let i = start + row * stride;
                    pixels.extend_from_slice(data.get(i..i+width)?);
                }
            }
        }
        if pixels.len() != size[0] * size[1] { return None; }
        Some(ColorImage::new(size, pixels))
    }

    pub(super) fn into_full(self) -> Option<ColorImage> {
        match self {
            Self::Full(image) => Some(image),
            Self::Parts { size: [w, h], .. } => self.crop([0, 0, w as u32, h as u32]),
        }
    }
}

pub(super) struct Plan {
    pub(super) pieces: Vec<PanPiece>,
    holes: Vec<Bounds>,
    copies: Vec<CopyRect>,
    scratch: CoverageScratch,
    collect_copies: bool,
    forecast: Option<(Bounds, egui::Vec2)>,
    bounds: Bounds,
}

impl Plan {
    fn empty(bounds: Bounds, collect_copies: bool) -> Self {
        Self {
            pieces: Vec::new(),
            holes: vec![bounds],
            copies: Vec::new(),
            scratch: CoverageScratch::default(),
            collect_copies,
            forecast: None,
            bounds,
        }
    }

    fn include(&mut self, piece: &PanPiece, key: &Key, view: ViewTransform) {
        if self.holes.is_empty() {
            return;
        }
        let Some([x, y]) = placement(piece, key, view) else {
            return;
        };
        let [w, h] = piece.pixels.resolution();
        let clip = |v: i64| v.clamp(0, i64::from(u32::MAX)) as u32;
        let cut = [clip(x), clip(y), clip(x.saturating_add(w as i64)), clip(y.saturating_add(h as i64))];
        if intersect_pan_bounds(cut, self.bounds).is_none() { return; }
        let used = subtract(&mut self.holes, cut, &mut self.scratch);
        if used.is_empty() {
            return;
        }
        self.pieces.push(piece.clone());
        // Commit and adoption only need the visible handles and remaining
        // holes. Only the worker reads the CPU copy descriptors.
        if !self.collect_copies { return; }
        for &dst in used {
            self.copies.push(CopyRect {
                pixels: piece.pixels.clone(),
                src: [
                    (i64::from(dst[0]) - x) as usize,
                    (i64::from(dst[1]) - y) as usize,
                ],
                dst,
            });
        }
    }

    pub(super) fn new(raster: &Raster, key: &Key, opts: &RenderOptions, bounds: Bounds) -> Self {
        let large = u64::from(bounds[2] - bounds[0]) * u64::from(bounds[3] - bounds[1]) >= 4_000_000;
        let bounds = if large && raster.retention_budget == RetentionBudget::Expanded
            && raster.zoom_target.is_none() && raster.pan.lead != egui::Vec2::ZERO
            && raster.key.as_ref().is_some_and(|k| k.zoom == key.zoom && k.same_but_view(key, true))
        {
            world_window(bounds, [opts.width, opts.height],
                [opts.view.origin_x, opts.view.origin_y], raster.pan.lead)
        } else { bounds };
        Self::for_view(raster, key, opts.view, bounds, true)
    }

    pub(super) fn set_forecast(&mut self, visible: Bounds, step: egui::Vec2) {
        self.forecast = Some((visible, step));
    }

    fn for_view(raster: &Raster, key: &Key, view: ViewTransform, bounds: Bounds, collect_copies: bool) -> Self {
        let mut plan = Self::empty(bounds, collect_copies);
        if let Some(frame) = &raster.composite_pan {
            for piece in &frame.pieces {
                plan.include(piece, key, view);
            }
        }
        if let (Some(old), Some(area), Some(texture), Some((pixels, true))) = (
            &raster.key,
            raster.page_rect,
            &raster.texture,
            &raster.pan_pixels,
        ) {
            plan.include(
                &PanPiece {
                    key: old.clone(),
                    area,
                    texture: texture.clone(),
                    pixels: pixels.clone(),
                },
                key,
                view,
            );
        }
        for piece in &raster.pan_fragments {
            plan.include(piece, key, view);
        }
        for level in raster
            .pan_regions
            .iter()
            .rev()
            .chain(raster.levels.iter().rev())
        {
            if let Some(pixels) = &level.pixels {
                plan.include(
                    &PanPiece {
                        key: level.key.clone(),
                        area: level.page_rect,
                        texture: level.texture.clone(),
                        pixels: pixels.clone(),
                    },
                    key,
                    view,
                );
            }
            for piece in &level.pieces {
                plan.include(piece, key, view);
            }
        }
        plan
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint(
        mut self,
        doc: &Document,
        page: PageId,
        opts: &RenderOptions,
        prepared: Option<&tracedraw_render::ProgressivePage>,
        lut: Option<&ProofLut>,
        cancel: &AtomicBool,
        direction: egui::Vec2,
        zoom_landing: bool,
        focus: Option<[u32; 2]>,
        turn: &mut Turn,
        ready: impl Fn([u32; 2], Arc<ColorImage>),
        viewport_ready: impl Fn(Bounds, Option<Bounds>, Viewport) -> bool,
    ) -> Option<PanPicture> {
        let [l, t, r, b] = self.bounds;
        if l >= r
            || t >= b
            || r > opts.width
            || b > opts.height
            || u64::from(r - l) * u64::from(b - t) > PAN_PATCH_PIXELS as u64
        {
            return None;
        }
        let size = [(r - l) as usize, (b - t) as usize];
        if !zoom_landing {
            schedule_bands(&mut self.holes, direction);
            if let Some((visible, _)) = self.forecast {
                // A single long hole may straddle the visible edge. Keep the
                // rest of its last world tile, but start off-screen rows only
                // after both exposed sides have been delivered.
                let near = world_window(visible, [opts.width, opts.height],
                    [opts.view.origin_x, opts.view.origin_y], direction);
                let mut scratch = CoverageScratch::default();
                subtract(&mut self.holes, near, &mut scratch);
                schedule_bands(&mut scratch.used, direction);
                schedule_bands(&mut self.holes, direction);
                scratch.used.append(&mut self.holes);
                self.holes = scratch.used;
            }
        }
        let missing: usize = self.holes.iter()
            .map(|&[x, y, right, bottom]| (right-x) as usize * (bottom-y) as usize)
            .sum();
        let reused = self.copies.first().filter(|_| self.copies.len() == 1).map(|c| c.dst);
        // Keep old textures and the new patches independent even when
        // crossing a large fraction of the screen in a single step.
        // Cold starts still publish a contiguous image.
        let pixels = size[0] * size[1];
        let sparse = !zoom_landing && !self.copies.is_empty()
            && (pixels >= 4_000_000 || (self.holes.len() <= 24 && missing <= pixels / 4));
        let mut image = if sparse {
            let mut tiles = self.copies;
            for tile in &mut tiles {
                let [x, y, right, bottom] = tile.dst;
                tile.dst = [x-l, y-t, right-l, bottom-t];
            }
            Viewport::Parts { size, tiles }
        } else {
            let mut full = transparent_picture(size)?;
            for copy in &self.copies {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let [x, y, right, bottom] = copy.dst;
                copy_rect(&copy.pixels, copy.src, &mut full, [x-l, y-t, right-l, bottom-t])?;
            }
            Viewport::Full(full)
        };
        if edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace",
                "pan plan viewport={} missing={missing} holes={} sparse={sparse}",
                size[0] * size[1], self.holes.len());
        }
        // The renderer bounds each batch of patch requests. One fragmented view
        // can have more holes without requiring a full-frame fallback.
        for (index, batch) in self.holes.chunks(24).enumerate() {
            let publish = |[x, y]: [u32; 2], pixmap: tiny_skia::Pixmap| {
                let patch = Arc::new(try_to_image(&pixmap, lut)?);
                let dst = [x-l, y-t, x-l+pixmap.width(), y-t+pixmap.height()];
                match &mut image {
                    Viewport::Full(full) => copy_rect(&patch, [0, 0], full, dst)?,
                    Viewport::Parts { tiles, .. } => tiles.push(CopyRect {
                        pixels: patch.clone(), src: [0, 0], dst,
                    }),
                }
                ready([x, y], patch);
                Some(())
            };
            if zoom_landing && index == 0 {
                tracedraw_render::visit_zoom_chunks_near(
                    doc, page, opts, batch, cancel, prepared, self.bounds, focus, publish,
                )?;
            } else {
                tracedraw_render::visit_pan_chunks_in_viewport(
                    doc, page, opts, batch, cancel, prepared, self.bounds, publish,
                )?;
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        // Publish only after handing back the visible turn. On wake, a new
        // viewport can start even if cancellation of this warm pass takes time.
        let reserve = !zoom_landing && direction != egui::Vec2::ZERO && turn.begin_pan_reserve();
        if !viewport_ready(self.bounds, reused, image) {
            return None;
        }
        if reserve && !cancel.load(Ordering::Relaxed) {
            let size = [opts.width, opts.height];
            if let Some((visible, step)) = self.forecast {
                if let Some(ahead) = second_step_bands(visible, self.bounds, size, step) {
                    let done = ahead.render(doc, page, opts, prepared, lut, cancel, step);
                    if edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace",
                            "pan second step strips={:?} complete={} cancelled={}",
                            ahead.strips, done.is_some(), cancel.load(Ordering::Relaxed));
                    }
                    if let Some(reserve) = done {
                        return Some(PanPicture::Reserve(reserve));
                    }
                }
            } else {
                let ahead = directional_pan_reserve(
                    &[[0, 0, size[0], size[1]]], self.bounds, size, direction,
                );
                if !ahead.is_empty() {
                    let _ = tracedraw_render::warm_pan_reserve(
                        doc, page, opts, &ahead, cancel, prepared, self.bounds,
                    );
                }
            }
        }
        Some(PanPicture::ViewportOnly)
    }
}

impl Raster {
    pub(super) fn accept_pan_reserve(&mut self, ctx: &Context, job: &Job, ready: Reserve) {
        let Some(wanted) = self.requested_picture.as_ref() else { return };
        let Some(area) = job.page_rect else { return };
        let mut grid = job.key.clone();
        let ppp = grid.ppp;
        let step = self.pan.step * ppp;
        if job.pan_viewport_ready.is_none() || job.cancel.load(Ordering::Relaxed)
            || !matches!(self.retention_budget, RetentionBudget::Expanded | RetentionBudget::Shared)
            || !self.strict_sharp || self.awaiting_page || self.follows_zoom || self.zoom_target.is_some()
            || grid.zoom != wanted.zoom || !grid.same_but_view(wanted, true)
            || ppp != ctx.pixels_per_point() || !step.is_finite() || step == egui::Vec2::ZERO
            || step.x * ready.step.x < 0. || step.y * ready.step.y < 0.
            || step.dot(ready.step) < 0.9 * step.length() * ready.step.length()
        {
            return;
        }
        // Match the worker's signed extension on the original pixel grid.
        // A negative pan adds pixels on the left or top of the source.
        let sx = area.width() / f64::from(grid.size.0);
        let sy = area.height() / f64::from(grid.size.1);
        let [dx, dy] = ready.shift;
        let [w, h] = ready.size;
        let x = area.x0 - f64::from(dx) * sx;
        let y = area.y1 + f64::from(dy) * sy;
        let extended = PageRect::new(x, y - f64::from(h) * sy, x + f64::from(w) * sx, y);
        grid.offset += egui::vec2(dx as f32, dy as f32) / ppp;
        grid.size = (w, h);
        let limit = ctx.input(|i| i.max_texture_side);
        let mut fresh = Vec::with_capacity(ready.parts.len());
        for (bounds, pixels) in ready.parts {
            let Some((key, area)) = pan_viewport_geometry(&grid, extended, bounds, ppp) else { continue };
            let (w, h) = key.size;
            if pixels.resolution() != [w as usize, h as usize] || w.max(h) as usize > limit {
                continue;
            }
            // Reuse an entire ready strip without copying. On a return trip
            // some of it can already be in GPU history. Upload just the gaps.
            let view = ViewTransform {
                zoom: sx.recip(), origin_x: -area.x0 / sx, origin_y: area.y1 / sy, stretch_y: 1.,
            };
            let mut plan = Plan::for_view(self, &key, view, [0, 0, w, h], false);
            let mut upload = |key, area, pixels: ColorImage| {
                if fresh.len() >= ZOOM_BAND_LIMIT { return; }
                let pixels = Arc::new(pixels);
                let texture = ctx.load_texture("pan edge", pixels.clone(), job.filter);
                fresh.push(PanPiece { key, area, texture, pixels });
            };
            if plan.pieces.is_empty() {
                upload(key, area, pixels);
            } else {
                schedule_bands(&mut plan.holes, step);
                for hole in plan.holes.into_iter().take(ZOOM_BAND_LIMIT) {
                    let Some((piece, rect)) = pan_viewport_geometry(&key, area, hole, ppp) else { continue };
                    if let Some(patch) = crop_pan_viewport(&pixels, hole) {
                        upload(piece, rect, patch);
                    }
                }
            }
        }
        if !fresh.is_empty() {
            if edge_trace_enabled() {
                let bytes: usize = fresh.iter().map(|p| p.pixels.pixels().len() * 4).sum();
                log::info!(target: "tracedraw::edge_trace",
                    "pan reserve upload ms={} pieces={} bytes={bytes}", edge_trace_ms(), fresh.len());
            }
            // The next Plan and the current strict compositor share these
            // very handles. Promotion removes them from the scratch budget.
            self.remember_pan_parts(fresh);
        }
    }

    /// The drag can reverse into pixels already uploaded by an unfinished
    /// edge job. Pin the visible mosaic before cancelling that job. Its
    /// current target still follows the normal viewport publication path.
    pub(super) fn adopt_uploaded_pan(
        &mut self,
        key: &Key,
        view: &View,
        ppp: f32,
        wanted: Rect,
    ) -> Option<(TextureId, Rect)> {
        let job = self.job.as_ref()?;
        if job.key == *key || job.key.zoom != key.zoom || !job.key.same_but_view(key, true) {
            return None;
        }
        let fresh = job.uploaded_parts()?;
        if fresh.is_empty() {
            return None;
        }
        let screen = whole_device_pixels(wanted, ppp);
        let w = (screen.width() * ppp).round() as u32;
        let h = (screen.height() * ppp).round() as u32;
        let vt = ViewTransform {
            zoom: f64::from(view.zoom * ppp),
            origin_x: f64::from((view.origin.x * ppp).round() - (screen.min.x * ppp).round()),
            origin_y: f64::from((view.origin.y * ppp).round() - (screen.min.y * ppp).round()),
            stretch_y: 1.0,
        };
        let mut plan = Plan::for_view(self, key, vt, [0, 0, w, h], false);
        for part in fresh {
            plan.include(part, key, vt);
        }
        if !plan.holes.is_empty() {
            return None;
        }
        let primary = plan.pieces.first()?.clone();
        let area = PageRect::new(
            -vt.origin_x / vt.zoom,
            (vt.origin_y - f64::from(h)) / vt.zoom,
            (f64::from(w) - vt.origin_x) / vt.zoom,
            vt.origin_y / vt.zoom,
        );
        let crop = Key {
            size: (w, h),
            offset: view.origin - screen.min,
            ..key.clone()
        };
        let at = exact_placement(&primary.key, key, primary.area, view, ppp)?;
        self.install_pan_parts(&crop, area, None, plan.pieces, &primary);
        Some((primary.texture.id(), at))
    }

    pub(super) fn retain_pan_parts(&mut self, job: &mut Job) {
        if let Some(mut parts) = job.pan_parts.take() {
            let uploaded = parts.split_off(parts.len().saturating_sub(job.arrived.len()));
            self.remember_pan_parts(uploaded);
        }
    }

    // A completed strip belongs to the pan history, not to the small
    // scratch queue for interrupted jobs. Account for a whole step as
    // one entry even when the renderer split it into many textures.
    fn retain_pan_step(&mut self, key: &Key, mut parts: Vec<PanPiece>) {
        if self.retention_budget == RetentionBudget::Critical {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        parts.retain(|p| {
            let id = p.texture.id();
            p.key.same_but_view(key, true) && seen.insert(id) && !self.parked_texture_id(id)
        });
        let Some(piece) = parts.pop() else { return };
        let mut level = self.parked_texture(piece.key, piece.texture, piece.area);
        level.bytes += piece.pixels.pixels().len() as u64 * 4;
        level.pixels = Some(piece.pixels);
        level.bytes += parts.iter().map(|p| {
            p.texture.byte_size() as u64 + p.pixels.pixels().len() as u64 * 4
        }).sum::<u64>();
        level.pieces = parts;
        if edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace",
                "pan history ms={} pieces={} bytes={} budget={:?}",
                edge_trace_ms(), level.pieces.len() + 1, level.bytes, self.retention_budget);
        }
        self.pan_regions.push(level);
        self.trim_retained_textures();
    }

    fn remember_pan_parts(&mut self, parts: Vec<PanPiece>) {
        let Some(key) = self.requested_picture.as_ref() else {
            return;
        };
        if self.retention_budget == RetentionBudget::Critical {
            self.pan_fragments.clear();
            return;
        }
        self.pan_fragments
            .retain(|p| p.key.same_cache_family(key, true));
        for p in parts.into_iter().filter(|p| p.key.same_but_view(key, true)) {
            if !self
                .pan_fragments
                .iter()
                .any(|q| q.texture.id() == p.texture.id())
            {
                self.pan_fragments.push(p);
            }
        }
        // Keep only the most recent interrupted areas outside the active view.
        let mut bytes = 0usize;
        let count = self
            .pan_fragments
            .iter()
            .rev()
            .take(ZOOM_BAND_LIMIT)
            .take_while(|p| {
                bytes = bytes.saturating_add(p.pixels.pixels().len().saturating_mul(8));
                bytes <= (KEPT_TEXTURE_BYTES / 3) as usize
            })
            .count();
        self.pan_fragments.drain(..self.pan_fragments.len() - count);
    }

    pub(super) fn commit_pan_parts(
        &mut self,
        ctx: &Context,
        image: impl Into<Viewport>,
        filter: TextureOptions,
        key: &Key,
        area: PageRect,
        ppp: f32,
        parts: Vec<PanPiece>,
    ) -> Result<(), Viewport> {
        let image = image.into();
        let (w, h) = key.size;
        if image.resolution() != [w as usize, h as usize] || w == 0 || h == 0 {
            return Err(image);
        }
        let view = ViewTransform {
            zoom: f64::from(w) / area.width(),
            origin_x: -area.x0 * f64::from(w) / area.width(),
            origin_y: area.y1 * f64::from(h) / area.height(),
            stretch_y: 1.0,
        };
        let mut plan = Plan::empty([0, 0, w, h], false);
        for piece in &parts {
            plan.include(piece, key, view);
        }
        let mut pieces = plan.pieces;
        let side = ctx.input(|i| i.max_texture_side).max(1);
        if pieces.is_empty() && matches!(&image, Viewport::Full(_)) && image.resolution().iter().all(|size| *size <= side) {
            let Viewport::Full(full) = image else { return Err(image) };
            let pixels = Arc::new(full);
            let texture = ctx.load_texture("pan viewport", pixels.clone(), filter);
            let primary = PanPiece {
                key: key.clone(),
                area,
                pixels,
                texture,
            };
            if edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace", "pan commit upload ms={} bytes={} pieces=1",
                    edge_trace_ms(), primary.pixels.pixels().len() * 4);
            }
            self.install_pan_parts(key, area, None, vec![primary.clone()], &primary);
            return Ok(());
        }
        // An unconsumed or dropped notification is harmless: the final CPU
        // viewport fills precisely the remaining holes in the resident mosaic.
        let mut pending = Vec::new();
        schedule_bands(&mut plan.holes, egui::Vec2::ZERO);
        for [l, t, r, b] in plan.holes {
            for y in (t..b).step_by(side) {
                for x in (l..r).step_by(side) {
                    let bounds = [
                        x,
                        y,
                        x.saturating_add(side as u32).min(r),
                        y.saturating_add(side as u32).min(b),
                    ];
                    let Some((piece_key, rect)) = pan_viewport_geometry(key, area, bounds, ppp)
                    else {
                        return Err(image);
                    };
                    let Some(patch) = image.shared_patch(bounds)
                        .or_else(|| image.crop(bounds).map(Arc::new)) else {
                        return Err(image);
                    };
                    pending.push((piece_key, rect, patch));
                }
            }
        }
        if edge_trace_enabled() {
            let bytes: usize = pending.iter().map(|(_, _, p)| p.pixels().len() * 4).sum();
            log::info!(target: "tracedraw::edge_trace", "pan commit upload ms={} bytes={bytes} pieces={}", edge_trace_ms(), pending.len());
        }
        for (piece_key, rect, pixels) in pending {
            let texture = ctx.load_texture("pan edge", pixels.clone(), filter);
            pieces.push(PanPiece {
                key: piece_key,
                area: rect,
                texture,
                pixels,
            });
        }
        let Some(primary) = pieces.first().cloned() else {
            return Err(image);
        };
        let whole = match image { Viewport::Full(full) => Some(full), Viewport::Parts { .. } => None };
        self.install_pan_parts(key, area, whole, pieces, &primary);
        Ok(())
    }

    pub(super) fn install_pan_parts(
        &mut self,
        key: &Key,
        area: PageRect,
        image: Option<ColorImage>,
        pieces: Vec<PanPiece>,
        primary: &PanPiece,
    ) {
        let used: std::collections::HashSet<_> = pieces.iter().map(|p| p.texture.id()).collect();
        self.park_composite(key);
        if let Some(frame) = self.composite_pan.take() {
            let obsolete = frame
                .pieces
                .into_iter()
                .filter(|old| !used.contains(&old.texture.id()))
                .collect();
            self.retain_pan_step(key, obsolete);
        } else if let (Some(old), Some(area), Some(texture)) =
            (&self.key, self.page_rect, &self.texture)
        {
            if old.same_cache_family(key, true)
                && !self.parked_texture_id(texture.id())
                && !used.contains(&texture.id())
            {
                if (old.zoom != key.zoom || old.quality != key.quality || old.draft != key.draft)
                    && !self.picture_failed
                {
                    let level = self.parked_front_texture(old.clone(), texture.clone(), area);
                    self.levels.push(level);
                    self.trim_retained_textures();
                } else if let Some((pixels, true)) = &self.pan_pixels {
                    let piece = PanPiece {
                        key: old.clone(),
                        area,
                        texture: texture.clone(),
                        pixels: pixels.clone(),
                    };
                    self.retain_pan_step(key, vec![piece]);
                }
            }
        }
        self.pan_fragments
            .retain(|old| !used.contains(&old.texture.id()));
        self.texture = Some(primary.texture.clone());
        self.key = Some(primary.key.clone());
        self.page_rect = Some(primary.area);
        self.keep_cpu_picture(&primary.pixels, &primary.key, Some(primary.area), true);
        if pieces.len() > 1 || primary.area != area {
            self.composite_pan = Some(CompositePan {
                key: key.clone(),
                area,
                pixels: image.map(Arc::new),
                pieces,
                painted: None,
            });
        }
        self.failed_key = None;
        self.picture_failed = false;
        self.awaiting_page = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, RawInput};
    use std::sync::mpsc::{channel, sync_channel};

    fn key(size: (u32, u32)) -> Key {
        Key {
            revision: 0,
            page: PageId(1),
            zoom: 1.0,
            ppp: 1.0,
            offset: egui::Vec2::ZERO,
            size,
            draft: false,
            quality: ViewQuality::default(),
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: true,
            proof: false,
            focus: None,
            pixels: None,
        }
    }

    fn pixels(x0: usize, width: usize, height: usize) -> ColorImage {
        let mut image = ColorImage::filled([width, height], Color32::TRANSPARENT);
        for (row, line) in image.pixels_mut().chunks_exact_mut(width).enumerate() {
            for (column, pixel) in line.iter_mut().enumerate() {
                *pixel = Color32::from_rgba_unmultiplied((x0 + column) as u8, row as u8, 94, 131);
            }
        }
        image
    }

    fn upload_pixels(out: &egui::FullOutput) -> usize {
        out.textures_delta
            .set
            .iter()
            .filter(|(id, _)| **id != TextureId::default())
            .flat_map(|(_, ds)| ds.iter())
            .map(|d| d.image.width() * d.image.height())
            .sum()
    }

    #[test]
    fn viewport_publication_releases_the_turn_before_waking_the_window() {
        static TURNS: Turns = Turns::new();
        let doc = Document::new("pan", tracedraw_core::geometry::Size::new(32., 24.));
        let opts = RenderOptions { width: 32, height: 24, ..Default::default() };
        let bounds = [0, 0, 32, 24];
        let mut plan = Plan::empty(bounds, true);
        plan.holes.clear();
        plan.copies.push(CopyRect {
            pixels: Arc::new(pixels(0, 32, 24)), src: [0, 0], dst: bounds,
        });
        let step = egui::vec2(6., 7.);
        plan.set_forecast(bounds, step);
        let cancel = AtomicBool::new(false);
        let mut turn = TURNS.take(true).unwrap();
        let result = plan.paint(
            &doc, doc.pages[0].id, &opts, None, None, &cancel, step, false, None, &mut turn,
            |_, _| panic!("the viewport was already covered"),
            |_, _, image| {
                assert_eq!(image.resolution(), [32, 24]);
                assert!(TURNS.state().pan_reserve);
                let _next = TURNS.take(true).expect("foreground turn free before wake");
                cancel.store(true, Ordering::Relaxed);
                true
            },
        );
        assert!(matches!(result, Some(PanPicture::ViewportOnly)));
        assert!(cancel.load(Ordering::Relaxed));
        drop(turn);
        assert!(!TURNS.state().pan_reserve);
        assert!(TURNS.take(true).is_some());
    }

    #[test]
    fn reserve_delivery_is_exact_on_the_shifted_grid_and_uploaded_only_once() {
        let ctx = Context::default();
        let step = egui::vec2(-1., -2.);
        let key = key((32, 24));
        let area = PageRect::new(0., -24., 32., 0.);
        let wanted = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(32., 24.));
        let view = View { zoom: 1., origin: egui::pos2(2., 4.) };
        let mut raster = Raster {
            requested_picture: Some(key.clone()), main_viewport: Some(wanted),
            strict_sharp: true, retention_budget: RetentionBudget::Expanded,
            ..Default::default()
        };
        raster.pan.step = step;
        let deliver = |r: &mut Raster, cancelled| {
            let (tx, rx) = channel();
            r.job = Some(Job {
                pan_parts: None, key: key.clone(), page_rect: Some(area), rx,
                cancel: Arc::new(AtomicBool::new(cancelled)), bands: None, incoming: None,
                arrived: Vec::new(), approximate: None, pan_viewport_ready: Some(area),
                size: key.size, filter: CANVAS_FILTER, fine: false,
            });
            let ready = Reserve {
                shift: [2, 4], size: [34, 28], step,
                parts: vec![([0, 0, 32, 4], pixels(0, 32, 4)), ([0, 4, 2, 24], pixels(0, 2, 20))],
            };
            tx.send(Some((JobPicture::PanReserve(ready), 0.12, true))).unwrap();
            let output = crate::raster::test_frame(&ctx, RawInput::default(), |_| {
                assert!(!r.poll_requested_job(&ctx, &key, &view, None, false, false));
            });
            upload_pixels(&output)
        };
        assert_eq!(deliver(&mut raster, true), 0);
        raster.requested_picture.as_mut().unwrap().revision += 1;
        assert_eq!(deliver(&mut raster, false), 0);
        raster.requested_picture = Some(key.clone());
        raster.pan.step = -step;
        assert_eq!(deliver(&mut raster, false), 0);
        raster.pan.step = step;
        raster.retention_budget = RetentionBudget::Reduced;
        assert_eq!(deliver(&mut raster, false), 0);
        raster.retention_budget = RetentionBudget::Expanded;
        assert_eq!(deliver(&mut raster, false), 32 * 4 + 2 * 20);
        assert_eq!(deliver(&mut raster, false), 0);
        assert_eq!(raster.pan_fragments.len(), 2);
        assert_eq!(raster.pan_fragments[0].area, PageRect::new(-2., 0., 30., 4.));
        let vt = ViewTransform { zoom: 1., origin_x: 2., origin_y: 4., stretch_y: 1. };
        let plan = Plan::for_view(&raster, &key, vt, [0, 0, 32, 24], true);
        assert_eq!(plan.holes, [[2, 4, 32, 24]]);
        assert_eq!(raster.strict_regions(&view, 1., wanted).len(), 2);
        // Simulate a reversal into a partially resident strip after a budget change.
        raster.retention_budget = RetentionBudget::Shared;
        raster.pan_fragments.clear();
        let old = Arc::new(pixels(0, 10, 4));
        let mut partial_key = key.clone();
        partial_key.size = (10, 4);
        raster.pan_fragments.push(PanPiece {
            key: partial_key, area: PageRect::new(-2., 0., 8., 4.),
            texture: ctx.load_texture("overlap", old.clone(), CANVAS_FILTER), pixels: old,
        });
        let _ = crate::raster::test_frame(&ctx, RawInput::default(), |_| {});
        assert_eq!(deliver(&mut raster, false), 22 * 4 + 2 * 20);
        assert_eq!(Plan::for_view(&raster, &key, vt, [0, 0, 32, 24], true).holes, [[2, 4, 32, 24]]);
    }

    #[test]
    fn second_step_collects_only_complete_stable_tiles() {
        let doc = Arc::new(Document::new("reserve", tracedraw_core::geometry::Size::new(800., 600.)));
        let page = doc.pages[0].id;
        let prepared = tracedraw_render::ProgressivePage::new_stable_pan(doc.clone(), page);
        let opts = RenderOptions {
            width: 512, height: 320, paper: true,
            view: ViewTransform { zoom: 1., origin_x: -60., origin_y: 470., stretch_y: 1. },
            ..Default::default()
        };
        let bounds = [0, 0, 512, 320];
        let step = egui::vec2(-8., -13.);
        let bands = second_step_bands(bounds, bounds, [512, 320], step).unwrap();
        let cancel = AtomicBool::new(false);
        assert!(bands.render(&doc, page, &opts, None, None, &cancel, step).is_none());
        let ready = bands.render(&doc, page, &opts, Some(&prepared), None, &cancel, step).unwrap();
        assert_eq!(ready.parts.len(), 2);
        for (bounds, image) in ready.parts {
            assert!(bands.strips.contains(&bounds));
            assert!(image.pixels().iter().all(|p| *p == Color32::WHITE));
        }
        cancel.store(true, Ordering::Relaxed);
        assert!(bands.render(&doc, page, &opts, Some(&prepared), None, &cancel, step).is_none());
    }

    #[test]
    fn second_step_covers_only_the_new_pixels_on_all_four_diagonals() {
        let area = |[l, t, r, b]: Bounds| u64::from(r - l) * u64::from(b - t);
        for sx in [-1.0, 1.0] {
            for sy in [-1.0, 1.0] {
                let l = if sx < 0. { 320 } else { 0 };
                let t = if sy < 0. { 320 } else { 0 };
                let step = egui::vec2(sx * 179.17, sy * 305.625);
                let bands = second_step_bands(
                    [l, t, l + 3407, t + 1893], [0, 0, 3727, 2213], [3727, 2213], step,
                ).unwrap();
                assert_eq!(bands.size, [3766, 2505]);
                let [dx, dy] = bands.shift;
                assert_eq!(dx, if sx < 0. { 39 } else { 0 });
                assert_eq!(dy, if sy < 0. { 292 } else { 0 });
                assert_eq!(bands.protected, [dx, dy, dx + 3727, dy + 2213]);
                let x = if sx < 0. { 0 } else { 359 };
                let y = if sy < 0. { 0 } else { 612 };
                let target = [x, y, x + 3407, y + 1893];
                assert_eq!(bands.strips.len(), 2);
                assert!(intersect_pan_bounds(bands.strips[0], bands.strips[1]).is_none());
                for &strip in &bands.strips {
                    assert_eq!(intersect_pan_bounds(strip, target), Some(strip));
                    assert!(intersect_pan_bounds(strip, bands.protected).is_none());
                }
                let overlap = intersect_pan_bounds(target, bands.protected).unwrap();
                let extra: u64 = bands.strips.iter().copied().map(area).sum();
                assert_eq!(area(overlap) + extra, area(target));
                assert!(extra <= 2 * 1024 * 1024);
            }
        }
    }

    #[test]
    fn a_stationary_or_covered_view_never_schedules_an_extra_pass() {
        let visible = [50, 50, 950, 950];
        let bounds = [0, 0, 1000, 1000];
        for d in [egui::Vec2::ZERO, egui::vec2(25., -25.), egui::vec2(f32::NAN, 4.)] {
            assert!(second_step_bands(visible, bounds, [1000, 1000], d).is_none());
        }
        let horizontal = second_step_bands(
            visible, bounds, [1000, 1000], egui::vec2(51., 0.),
        ).unwrap();
        assert_eq!(horizontal.strips, vec![[1000, 50, 1052, 950]]);
        let capped = second_step_bands(
            [0, 0, 7000, 1000], [0, 0, 7000, 1000], [7000, 1000], egui::vec2(0., 300.),
        ).unwrap();
        assert_eq!(capped.strips, vec![[0, 1000, 7000, 1299]]);
        assert!(second_step_bands(visible, bounds, [900, 900], egui::vec2(10., 100.)).is_none());
    }

    #[test]
    fn world_window_stays_in_visible_tiles_across_signed_origins() {
        let b = [100, 120, 3508, 2013];
        for o in [-7001., 0., 2048.] {
            for d in [-1., 1.] {
                let w = world_window(b, [3800, 2300], [o, o], egui::vec2(d, -d));
                for i in 0..4 {
                    let tile = |x: u32| (i64::from(x) - o as i64 - if i >= 2 { 1 } else { 0 }).div_euclid(256);
                    assert_eq!(tile(w[i]), tile(b[i]));
                    assert!(if i < 2 { w[i] <= b[i] } else { w[i] >= b[i] });
                }
            }
        }
        assert_eq!(world_window(b, [3800, 2300], [0.5, 0.], egui::vec2(1., 1.)), b);
    }

    #[test]
    fn missing_overview_starts_during_navigation_with_a_shared_snapshot() {
        let doc = Arc::new(Document::new("pan", tracedraw_core::geometry::Size::new(100., 80.)));
        let page = doc.pages[0].id;
        let mut request = key((600,480));
        request.page = page;
        let mut r = Raster {
            snapshot: Some(doc.clone()), requested_picture: Some(request),
            strict_sharp: true, strict_view: Some(View::default()), ..Default::default()
        };
        let mut view = View::default();
        view.pan(egui::vec2(30., -50.));
        let ctx = Context::default();
        let mut out = ctx.run_ui(RawInput::default(), |ui| {
            let _ = r.backdrop(ui.ctx(), &doc, page, PageRect::new(0.,0.,100.,80.),
                &view, Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(600.,480.)), 0,
                false,false,true,false);
        });
        out.textures_delta.clear();
        assert_eq!(r.backdrops, 1);
        assert!(r.kept_copy().is_none());
    }

    #[test]
    fn ready_tiles_join_without_losing_pixels_or_covering_a_missing_corner() {
        let tile = |x: u32, y: u32, c| {
            ([x,y,x+2,y+2], Arc::new(ColorImage::filled([2,2], egui::Color32::from_gray(c))))
        };
        let mut batch = vec![tile(7,5,1), tile(5,7,2), tile(5,5,3)];
        let l = join_ready(batch.clone(), 4096);
        assert_eq!(l.len(), 2);
        assert!(l.iter().all(|(b,_)| intersect_pan_bounds(*b, [7,7,9,9]).is_none()));
        batch.push(tile(7,7,4));
        assert_eq!(join_ready(batch.clone(), 3).len(), 4);
        let whole = join_ready(batch, 4096);
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].0, [5,5,9,9]);
        let colors: Vec<_> = whole[0].1.pixels().iter().map(|p| p.r()).collect();
        assert_eq!(colors, [3,3,1,1, 3,3,1,1, 2,2,4,4, 2,2,4,4]);
    }

    #[test]
    fn pan_bands_preserve_exact_coverage_in_both_directions() {
        let source = vec![[4, 0, 6, 2], [4, 2, 6, 4], [0, 4, 2, 6], [2, 4, 6, 6]];
        for sign in [-1., 1.] {
            let mut h = source.clone();
            schedule_bands(&mut h, egui::vec2(sign, 0.));
            assert_eq!(h.len(), 2);
            assert_eq!(h[0][0], if sign > 0. { 4 } else { 0 });
            for y in 0..6 {
                for x in 0..6 {
                    let hits = |v: &[Bounds]| v.iter().filter(|&&[l,t,r,b]|
                        l <= x && x < r && t <= y && y < b).count();
                    assert_eq!(hits(&source), hits(&h));
                }
            }
        }
    }

    #[test]
    fn pan_shares_exact_tiles_but_never_a_clipped_source() {
        let tile = Arc::new(pixels(0, 4, 2));
        let view = Viewport::Parts { size: [8, 2], tiles: vec![
            CopyRect { pixels: tile.clone(), src: [0, 0], dst: [4, 0, 8, 2] },
            CopyRect { pixels: tile.clone(), src: [1, 0], dst: [0, 0, 3, 2] },
        ] };
        assert!(Arc::ptr_eq(&tile, &view.shared_patch([4, 0, 8, 2]).unwrap()));
        assert!(view.shared_patch([0, 0, 3, 2]).is_none());
        assert!(view.shared_patch([4, 0, 7, 2]).is_none());
    }

    #[test]
    fn sparse_pan_recovers_dropped_edge_without_copying_the_overlapping_frame() {
        let ctx = Context::default();
        let k = key((64, 3));
        let area = PageRect::new(1.0, 0.0, 65.0, 3.0);
        let mut raster = Raster::default();
        let old = Arc::new(pixels(0, 64, 3));
        let edge = Arc::new(pixels(64, 1, 3));
        let sparse = || Viewport::Parts {
            size: [64, 3],
            tiles: vec![
                CopyRect { pixels: old.clone(), src: [1, 0], dst: [0, 0, 63, 3] },
                CopyRect { pixels: edge.clone(), src: [0, 0], dst: [63, 0, 64, 3] },
            ],
        };
        assert_eq!(sparse().into_full().unwrap().pixels(), pixels(1, 64, 3).pixels());
        let mut pieces = Vec::new();
        let _ = crate::raster::test_frame(&ctx, RawInput::default(), |_| {
            pieces.push(PanPiece {
                key: k.clone(),
                area: PageRect::new(0.0, 0.0, 64.0, 3.0),
                texture: ctx.load_texture("resident", old.clone(), CANVAS_FILTER),
                pixels: old.clone(),
            });
        });
        let out = crate::raster::test_frame(&ctx, RawInput::default(), |_| {
            raster.commit_pan_parts(&ctx, sparse(), CANVAS_FILTER, &k, area, 1.0,
                std::mem::take(&mut pieces)).unwrap();
        });
        assert_eq!(upload_pixels(&out), 3);
        let frame = raster.composite_pan.as_ref().unwrap();
        assert!(frame.pixels.is_none());
        assert_eq!(frame.pieces.len(), 2);
        assert!(Arc::ptr_eq(&frame.pieces[0].pixels, &old));
        assert_eq!(frame.pieces[1].pixels.pixels(), edge.pixels());
    }

    #[test]
    fn sparse_pan_scanlines_preserve_first_hit_and_source_offsets() {
        let foreground = Arc::new(pixels(112, 7, 8));
        let background = Arc::new(pixels(5, 12, 9));
        let view = Viewport::Parts {
            size: [10, 8],
            tiles: vec![
                CopyRect { pixels: foreground.clone(), src: [1, 2], dst: [3, 2, 7, 5] },
                CopyRect { pixels: background.clone(), src: [7, 1], dst: [6, 0, 10, 8] },
                CopyRect { pixels: background.clone(), src: [1, 1], dst: [0, 0, 8, 8] },
            ],
        };
        for [l,t,r,b] in [[0,0,10,8], [2,1,9,7], [4,3,8,5], [5,4,6,5]] {
            let result = view.crop([l,t,r,b]).expect("complete crop");
            let mut expected = Vec::new();
            for y in t..b {
                for x in l..r {
                    let pixel = if (3..7).contains(&x) && (2..5).contains(&y) {
                        foreground.pixels()[(7*y + x - 2) as usize]
                    } else {
                        background.pixels()[(12*(y+1) + x + 1) as usize]
                    };
                    expected.push(pixel);
                }
            }
            assert_eq!(result.pixels(), expected.as_slice());
        }
    }

    #[test]
    fn sparse_pan_rejects_bad_source_span_even_with_complete_bounds() {
        for src in [[1, 0], [0, 1], [usize::MAX, 0]] {
            let view = Viewport::Parts {
                size: [4, 3],
                tiles: vec![CopyRect {
                    pixels: Arc::new(pixels(0, 4, 3)), src, dst: [0, 0, 4, 3],
                }],
            };
            assert!(view.into_full().is_none());
        }
    }

    #[test]
    fn sparse_pan_rejects_incomplete_coverage() {
        let partial = Viewport::Parts {
            size: [4, 2],
            tiles: vec![CopyRect {
                pixels: Arc::new(pixels(0, 3, 2)),
                src: [0, 0],
                dst: [0, 0, 3, 2],
            }],
        };
        assert!(partial.crop([1, 0, 3, 2]).is_some());
        assert!(partial.into_full().is_none());
    }

    #[test]
    fn completed_pan_step_is_budgeted_once_and_rejects_stale_parts() {
        let ctx = Context::default();
        let k = key((4, 6));
        let mut raster = Raster::default();
        let pieces: Vec<_> = (0..8).map(|i| {
            let pixels = Arc::new(pixels(i * 4, 4, 6));
            let x = (i * 4) as f64;
            PanPiece {
                key: k.clone(),
                area: PageRect::new(x, -6.0, x + 4.0, 0.0),
                texture: ctx.load_texture("strip", pixels.clone(), CANVAS_FILTER),
                pixels,
            }
        }).collect();
        let mut stale = k.clone();
        stale.revision += 1;
        raster.retain_pan_step(&stale, pieces.clone());
        assert!(raster.pan_regions.is_empty());
        raster.retain_pan_step(&k, pieces.clone());
        raster.retain_pan_step(&k, pieces.clone());
        assert_eq!(raster.pan_regions.len(), 1);
        assert_eq!(raster.pan_regions[0].bytes, 8 * 4 * 6 * 8);
        assert!(raster.pan_fragments.is_empty());
        raster.retention_budget = RetentionBudget::Critical;
        raster.trim_retained_textures();
        raster.retain_pan_step(&k, pieces);
        assert!(raster.pan_regions.is_empty());
    }

    #[test]
    fn ordinary_crops_cannot_complete_a_world_tile_mosaic() {
        let ctx = Context::default();
        let full = key((8, 6));
        let half = key((4, 6));
        let left = PageRect::new(0.0, -6.0, 4.0, 0.0);
        let right = PageRect::new(4.0, -6.0, 8.0, 0.0);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8.0, 6.0));
        let view = View {
            zoom: 1.0,
            origin: egui::Pos2::ZERO,
        };
        let mut raster = Raster {
            strict_sharp: true,
            main_viewport: Some(screen),
            requested_picture: Some(full.clone()),
            ..Default::default()
        };
        raster.accept_picture(
            &ctx,
            pixels(0, 4, 6),
            CANVAS_FILTER,
            half.clone(),
            Some(left),
            None,
            false,
        );
        let plain = raster.texture.as_ref().unwrap().id();
        let pixels = Arc::new(pixels(4, 4, 6));
        let texture = ctx.load_texture("world tile", pixels.clone(), CANVAS_FILTER);
        let tile = texture.id();
        raster.pan_fragments.push(PanPiece {
            key: half,
            area: right,
            texture,
            pixels,
        });
        assert!(raster.ready_exact_pan(&full, &view, 1.0, screen).is_none());
        let (exact, fallback) = raster.strict_frame(&view, 1.0, screen);
        assert_eq!(exact, vec![(tile, view.rect_to_screen(right))]);
        assert_eq!(fallback, vec![(plain, view.rect_to_screen(left))]);
        assert_eq!(
            raster.ready_exact_pan(&full, &view, 1.0, view.rect_to_screen(left)),
            Some((plain, view.rect_to_screen(left)))
        );
    }

    #[test]
    fn fully_uploaded_job_finishes_its_target_or_hands_off_a_covered_reversal() {
        for reverse in [false, true] {
            let ctx = Context::default();
            let doc = Document::default();
            let page = doc.pages[0].id;
            let key = Key {
                page,
                ..key((8, 6))
            };
            let area = PageRect::new(0.0, -6.0, 8.0, 0.0);
            let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8.0, 6.0));
            let mut view = View {
                zoom: 1.0,
                origin: egui::Pos2::ZERO,
            };
            let (send, rx) = channel();
            let (tile, bands) = sync_channel(1);
            let cancel = Arc::new(AtomicBool::new(false));
            let mut raster = Raster {
                strict_sharp: true,
                main_viewport: Some(screen),
                requested_picture: Some(key.clone()),
                job: Some(Job {
                    pan_parts: Some(Vec::new()),
                    key,
                    page_rect: Some(area),
                    rx,
                    cancel: cancel.clone(),
                    bands: Some(PreviewInbox { regular: bands, cursor: None, expanded_landing: false }),
                    incoming: None,
                    arrived: Vec::new(),
                    approximate: None,
                    pan_viewport_ready: None,
                    size: (8, 6),
                    filter: CANVAS_FILTER,
                    fine: true,
                }),
                ..Default::default()
            };
            tile.send(([0, 0], pixels(0, 8, 6).into(), false)).unwrap();
            let first = crate::raster::test_frame(&ctx, RawInput::default(), |_| assert!(raster.poll_job(&ctx)));
            assert_eq!(upload_pixels(&first), 48);
            let ask = |r: &mut Raster, view: &View, rect: Rect| {
                crate::raster::test_frame(&ctx, RawInput::default(), |_| {
                    r.texture(
                        &ctx, &doc, page, view, rect, None, 0, false, false, true, false, None,
                        None,
                    );
                })
            };
            // All pixels have arrived, but the complete viewport message is
            // still in flight. Keep its worker and textures alive.
            let waiting = ask(&mut raster, &view, screen);
            assert_eq!(upload_pixels(&waiting), 0);
            assert!(!cancel.load(Ordering::Relaxed));
            assert!(raster.job.is_some());
            send.send(Some((
                JobPicture::PanViewport {
                    image: pixels(0, 8, 6).into(),
                    bounds: [0, 0, 8, 6],
                    reused: None,
                    ppp: 1.0,
                },
                0.1,
                true,
            )))
            .unwrap();
            let wanted = if reverse {
                view.pan(egui::vec2(-4.0, 0.0));
                Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(4.0, 6.0))
            } else {
                screen
            };
            raster.main_viewport = Some(wanted);
            let shown = ask(&mut raster, &view, wanted);
            assert_eq!(raster.render_count(), 0);
            assert_eq!(upload_pixels(&shown), 0);
            assert!(regions_cover(
                wanted,
                &raster.strict_regions(&view, 1.0, wanted)
            ));
            assert_eq!(cancel.load(Ordering::Relaxed), reverse);
        }
    }

    #[test]
    fn interrupted_patch_delivery_and_final_crop_upload_only_uncovered_pixels() {
        let ctx = Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8.0, 6.0));
        let mut raster = Raster {
            strict_sharp: true,
            main_viewport: Some(screen),
            ..Default::default()
        };
        let base = key((8, 6));
        let old = PageRect::new(0.0, 0.0, 8.0, 6.0);
        let _ = crate::raster::test_frame(&ctx, RawInput::default(), |_| {
            raster.accept_picture(
                &ctx,
                pixels(0, 8, 6),
                CANVAS_FILTER,
                base.clone(),
                Some(old),
                None,
                true,
            )
        });

        // The visible view shifts half a screen, with reserve on all sides.
        let target = key((24, 18));
        let full = PageRect::new(-4.0, -6.0, 20.0, 12.0);
        let visible = [8, 6, 16, 12];
        let opts = RenderOptions {
            width: 24,
            height: 18,
            view: ViewTransform {
                zoom: 1.0,
                origin_x: 4.0,
                origin_y: 12.0,
                stretch_y: 1.0,
            },
            ..Default::default()
        };
        let plan = Plan::new(&raster, &target, &opts, visible);
        assert_eq!(plan.holes, [[12, 6, 16, 12]]);
        let (send, rx) = channel();
        let (tile, bands) = sync_channel(1);
        raster.requested_picture = Some(target.clone());
        raster.job = Some(Job {
            pan_parts: Some(plan.pieces),
            key: target,
            page_rect: Some(full),
            rx,
            cancel: Default::default(),
            bands: Some(PreviewInbox { regular: bands, cursor: None, expanded_landing: false }),
            incoming: None,
            arrived: Vec::new(),
            approximate: None,
            pan_viewport_ready: None,
            size: (24, 18),
            filter: CANVAS_FILTER,
            fine: true,
        });
        tile.send(([12, 6], pixels(8, 2, 6).into(), false))
            .expect("partial edge");
        assert!(
            tile.try_send(([14, 6], pixels(10, 2, 6).into(), false)).is_err(),
            "simulate a dropped tile"
        );
        let first = crate::raster::test_frame(&ctx, RawInput::default(), |_| assert!(raster.poll_job(&ctx)));
        assert_eq!(upload_pixels(&first), 12, "only the first half of the edge");
        let current_job = raster.job.as_ref().expect("painting");
        assert!(
            current_job.incoming.is_none(),
            "no transparent sheet texture"
        );
        let first_texture = current_job
            .pan_parts
            .as_ref()
            .unwrap()
            .last()
            .unwrap()
            .texture
            .id();
        send.send(Some((
            JobPicture::PanViewport {
                image: pixels(4, 8, 6).into(),
                bounds: visible,
                reused: Some([8, 6, 12, 12]),
                ppp: 1.0,
            },
            0.1,
            true,
        )))
        .unwrap();
        let last = crate::raster::test_frame(&ctx, RawInput::default(), |_| assert!(raster.poll_job(&ctx)));
        assert_eq!(upload_pixels(&last), 12, "only the dropped tile at commit");
        let frame = raster.composite_pan.as_ref().expect("resident mosaic");
        assert!(frame.pieces.iter().any(|p| p.texture.id() == first_texture));
        for piece in &frame.pieces {
            assert_eq!(
                *piece.pixels,
                pixels(piece.area.x0 as usize, piece.pixels.resolution()[0], 6)
            );
        }
        send.send(Some((JobPicture::PanViewportOnly, 0.2, true)))
            .unwrap();
        let reserve = crate::raster::test_frame(&ctx, RawInput::default(), |_| assert!(!raster.poll_job(&ctx)));
        assert_eq!(upload_pixels(&reserve), 0);
    }

    #[test]
    fn tiny_pans_do_not_reupload_the_overlap_after_twenty_four_pieces() {
        let ctx = Context::default();
        let key = key((64, 3));
        let area = |x: u32| PageRect::new(f64::from(x), 0.0, f64::from(x + 64), 3.0);
        let mut raster = Raster {
            strict_sharp: true,
            main_viewport: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 3.0))),
            requested_picture: Some(key.clone()),
            ..Default::default()
        };
        let _ = crate::raster::test_frame(&ctx, RawInput::default(), |_| {
            raster.accept_picture(
                &ctx,
                pixels(0, 64, 3),
                CANVAS_FILTER,
                key.clone(),
                Some(area(0)),
                None,
                true,
            )
        });
        for x in 1..=128 {
            let opts = RenderOptions {
                width: 64,
                height: 3,
                view: ViewTransform {
                    zoom: 1.0,
                    origin_x: -f64::from(x),
                    origin_y: 3.0,
                    stretch_y: 1.0,
                },
                ..Default::default()
            };
            let plan = Plan::new(&raster, &key, &opts, [0, 0, 64, 3]);
            assert_eq!(plan.holes, [[63, 0, 64, 3]]);
            let out = crate::raster::test_frame(&ctx, RawInput::default(), |_| {
                raster
                    .commit_pan_parts(
                        &ctx,
                        pixels(x as usize, 64, 3),
                        CANVAS_FILTER,
                        &key,
                        area(x),
                        1.0,
                        plan.pieces.clone(),
                    )
                    .unwrap();
            });
            assert_eq!(upload_pixels(&out), 3, "new column at {x}");
            assert!(raster.composite_pan.as_ref().unwrap().pieces.len() <= 64);
        }
        // Repainting the final 64 one-pixel columns can replay the submitted
        // clips directly. The retained list expires on another canvas grid.
        let screen = raster.main_viewport.unwrap();
        let view = View { zoom: 1.0, origin: egui::pos2(-128.0, 3.0) };
        assert!(raster.cacheable_mosaic(&view, 1.0, screen));
        let (regions, fallback) = raster.strict_frame(&view, 1.0, screen);
        assert!(fallback.is_empty());
        let mut covered = Vec::new();
        let mut clips = Vec::new();
        for (tex, at) in regions {
            let visible = screen.intersect(at);
            for clip in crate::canvas::outside(visible, &covered) {
                clips.push((tex, at, clip));
            }
            covered.push(visible);
        }
        assert_eq!(clips.len(), 64);
        let address = clips.as_ptr();
        raster.remember_mosaic_clips(view, screen, clips);
        for _ in 0..2 {
            let ready = raster.cached_mosaic(&view, 1.0, screen).unwrap();
            assert_eq!(ready.as_ptr(), address);
            assert_eq!(ready.iter().map(|(_, _, clip)| clip.area()).sum::<f32>(), screen.area());
        }
        let moved = View { origin: view.origin + egui::vec2(1.0, 0.0), ..view };
        assert!(raster.cached_mosaic(&moved, 1.0, screen).is_none());
        assert!(raster.cached_mosaic(&view, 1.25, screen).is_none());
        raster.requested_picture.as_mut().unwrap().proof = true;
        assert!(raster.cached_mosaic(&view, 1.0, screen).is_none());
        raster.requested_picture.as_mut().unwrap().proof = false;
        let reverse = RenderOptions {
            width: 64,
            height: 3,
            view: ViewTransform {
                zoom: 1.0,
                origin_x: -127.0,
                origin_y: 3.0,
                stretch_y: 1.0,
            },
            ..Default::default()
        };
        assert!(Plan::new(&raster, &key, &reverse, [0, 0, 64, 3])
            .holes
            .is_empty());
    }
}
