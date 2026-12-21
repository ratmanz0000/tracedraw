//! Direct presentation of the GPU layers. Only the main canvas enters here.
use super::{
    whole_device_pixels, Context, Document, PageId, Raster, Rect, TextureId, View, ViewTransform,
};
use crate::extreme_gpu;
use egui::{pos2, vec2, Color32, Painter};
use std::sync::Arc;
use std::time::{Duration, Instant};
mod layers;
use layers::Layers;

#[derive(PartialEq, Eq, Clone, Copy)]
struct Source {
    sampling: (bool, bool),
    instance: u64,
    page: PageId,
    revision: u64,
    complex_effects: bool,
}

pub(super) struct Direct {
    source: Source,
    // Keep registrations alive together with the frame, never cache bare ids
    // after the owner has polled another camera or released its textures.
    last: Option<(View, Rect, f32, Frame)>,
    bridge: Option<Box<Direct>>,
    // The damage worker consumes move_commit before the next UI pass.
    // Keep its validated destination until the replacement takes ownership.
    move_to: Option<u64>,
    canvas: extreme_gpu::Canvas,
    labels: Arc<std::sync::Mutex<tracedraw_render::extreme_scene::LabelCache>>,
    background: Layers<Document, Raster>,
    carry: Option<UnderlaySeed>,
    undo_pixels: ReturnSlot,
    idle_move: Option<IdleMove>,
    stationary: Option<Arc<PendingStationary>>,
    detail: Option<Box<Raster>>,
    // Moving Canvas into the next revision must not lose the identity
    // of the detail pixels still displayed by the bridge.
    transferred_window: std::sync::Weak<Document>,
    // Identity only. The canvas owns and invalidates the actual mip.
    resident_zoom: Option<(TextureId, f64)>,
    pub(super) shown_zoom: Option<f32>,
    settled: Option<(View, Rect, f32)>,
    lower: Option<(super::Key, Piece)>,
    startup: Option<Instant>,
    waiting_for_underlay: bool,
    base_ready: Option<Instant>,
    cpu_only: bool,
}

#[derive(Clone)]
pub(crate) struct Frame {
    background: Vec<Piece>,
    top: Option<TextureId>,
    // Exact CPU bands can arrive before the GPU text. Keep the file
    // picture outside their coverage until the whole scene is ready.
    early: Option<(Option<TextureId>, Vec<Rect>)>,
    enlarged: Option<egui::epaint::PaintCallback>,
    at: Rect,
}

#[derive(Clone, Copy)]
struct Piece {
    id: TextureId,
    at: Rect,
    uv: Rect,
    clip: Rect,
}

// The CPU picture already contains the bitmap, including its alpha.
// Fill only uncovered pixels, even with a fragmented pan texture.
fn fill_gaps(pieces: &mut Vec<Piece>, overview: Piece) {
    let visible = overview.at.intersect(overview.clip);
    if !visible.is_positive() || pieces.iter().any(|p| p.at.intersect(p.clip).contains_rect(visible)) {
        return;
    }
    let holes: Vec<_> = pieces.iter().map(|p| p.at.intersect(p.clip))
        .filter(|r| r.is_positive()).collect();
    let before = pieces.len();
    for clip in crate::canvas::outside(visible, &holes) {
        pieces.push(Piece { clip, ..overview });
    }
    if pieces.len() > before && super::edge_trace_enabled() {
        log::info!(target: "tracedraw::edge_trace", "extreme overview ms={} gaps={}",
            super::edge_trace_ms(), pieces.len() - before);
    }
}

#[test]
fn overview_fills_pan_gaps_without_double_blending() {
    let rect = |x, y| Rect::from_min_max(pos2(x, 0.), pos2(y, 10.));
    let base = Piece {
        id: TextureId::Managed(0),
        at: rect(0., 100.),
        clip: rect(0., 100.),
        uv: Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
    };
    let mut parts = vec![Piece { at: rect(-10., 40.), ..base }, Piece { clip: rect(70., 100.), ..base }];
    fill_gaps(&mut parts, base);
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[2].clip, rect(40., 70.));
    fill_gaps(&mut parts, base);
    assert_eq!(parts.len(), 3);
    let mut away = vec![Piece { at: rect(110., 210.), ..base }];
    fill_gaps(&mut away, base);
    assert_eq!(away[1].clip, base.clip);
}

// Check only the visible bitmap plane, before transparent marks are added.
// A partial pan texture may span the page but still be clipped to one strip.
fn bitmap_covered(pieces: &[Piece], visible: Rect) -> bool {
    if !visible.is_finite() { return false; }
    if !visible.is_positive() { return true; }
    let clips = pieces.iter().map(|p| p.at.intersect(p.clip));
    if clips.clone().any(|r| r.contains_rect(visible)) { return true; }
    let covered: Vec<_> = clips.filter(|r| r.is_positive()).collect();
    crate::canvas::outside(visible, &covered).is_empty()
}

#[test]
fn bitmap_window_needs_coverage_before_marks_can_be_shown() {
    let rect = |x, y| Rect::from_min_max(pos2(x, 0.), pos2(y, 10.));
    let viewport = rect(0., 100.);
    let base = Piece {
        id: TextureId::Managed(1), at: viewport, clip: viewport,
        uv: Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
    };
    let mut pieces = vec![Piece { clip: rect(0., 49.), ..base }, Piece { at: rect(50., 100.), ..base }];
    assert!(!bitmap_covered(&[], viewport));
    assert!(!bitmap_covered(&pieces, viewport));
    assert!(bitmap_covered(&pieces, rect(50., 100.)));
    fill_gaps(&mut pieces, Piece { id: TextureId::Managed(2), ..base });
    assert!(bitmap_covered(&pieces, viewport));
    assert_eq!(pieces.last().unwrap().clip, rect(49., 50.));
}

// Bound temporary draw calls during a pan. If the limit is reached,
// remaining gaps still have the plain bitmap underneath.
const MAX_MARK_CLIPS: usize = 16;

fn append_cached_marks(
    pieces: &mut Vec<Piece>, marks_start: usize, rect: Rect, levels: impl Iterator<Item = Piece>,
) {
    let marks = pieces.iter().skip(marks_start);
    if marks.clone().any(|p| p.at.intersect(p.clip).contains_rect(rect)) {
        return;
    }
    // A cold scale often has no compatible texture. Avoid constructing the
    // coverage and gap lists until there is something to composite.
    let mut levels = levels.peekable();
    if levels.peek().is_none() {
        return;
    }
    let covered: Vec<_> = marks.map(|p| p.at.intersect(p.clip)).filter(|r| r.is_positive()).collect();
    let mut gaps = crate::canvas::outside(rect, &covered);
    let before = pieces.len();
    while !gaps.is_empty() && pieces.len() - before < MAX_MARK_CLIPS {
        let Some(piece) = levels.next() else { break };
        let visible = piece.at.intersect(piece.clip);
        // Subtract each accepted patch only from the gap that supplied it.
        // Earlier levels retain priority, even for translucent marks.
        for i in (0..gaps.len()).rev() {
            let Some(&gap) = gaps.get(i) else { continue };
            let clip = gap.intersect(visible);
            if !clip.is_positive() {
                continue;
            }
            pieces.push(Piece { clip, ..piece });
            if pieces.len() - before == MAX_MARK_CLIPS {
                return;
            }
            gaps.swap_remove(i);
            if clip != gap {
                gaps.extend(crate::canvas::outside(gap, &[clip]));
            }
        }
    }
}

// A newer pan from another zoom must not cover a native-scale return.
// Keep recency within each group and only visit fallbacks for remaining gaps.
fn matching_scale_first<T>(
    items: impl Iterator<Item = T> + Clone,
    exact_only: bool,
    matches: impl Fn(&T) -> bool + Copy,
) -> impl Iterator<Item = T> {
    let fallback = (!exact_only).then(|| items.clone().filter(move |item| !matches(item)));
    items.filter(matches).chain(fallback.into_iter().flatten())
}

#[test]
fn cached_marks_prefer_native_scale_before_newer_reprojections() {
    let cached = [(1, 2, 1), (2, 4, 2), (3, 4, 1), (4, 4, 2), (5, 8, 2)];
    let ordered = matching_scale_first(cached.into_iter(), false, |&(_, z, dpi)| z == 4 && dpi == 2);
    assert!(ordered.map(|(id, _, _)| id).eq([2, 4, 1, 3, 5]));
    let visits = std::cell::Cell::new(0);
    let native = matching_scale_first(cached.into_iter(), true, |&(_, z, dpi)| {
        visits.set(visits.get() + 1);
        z == 4 && dpi == 2
    });
    assert!(native.map(|(id, _, _)| id).eq([2, 4]));
    assert_eq!(visits.get(), cached.len());
}

fn fill_cached_marks(
    background: &mut Vec<Piece>, marks_start: usize, raster: &Raster, view: &View, ppp: f32, rect: Rect,
) {
    cached_marks(background, marks_start, raster, view, ppp, rect, false);
}

fn cached_marks(
    background: &mut Vec<Piece>, marks_start: usize, raster: &Raster, view: &View, ppp: f32,
    rect: Rect, exact_only: bool,
) {
    if raster.pan_regions.is_empty() && raster.levels.is_empty() {
        return;
    }
    // A queued worker may not own a job yet. Match the requested drawing,
    // never the revision of a stale front still shown during the handoff.
    let Some(key) = raster.requested_picture.as_ref() else { return };
    if key.preview.is_some() || key.focus.is_some() || key.draft || raster.picture_failed {
        return;
    }
    let full = Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.));
    let cached = raster.pan_regions.iter().rev().chain(raster.levels.iter().rev());
    let levels = matching_scale_first(cached, exact_only, |level| {
        level.key.zoom == view.zoom && level.key.ppp == ppp
    }).filter_map(|level| {
        if level.key.draft || !level.key.same_but_view(key, true)
            || level.other_textures().next().is_some()
            || level.texture.size() != [level.key.size.0 as usize, level.key.size.1 as usize]
        {
            return None;
        }
        let at = super::exact_placement(&level.key, key, level.page_rect, view, ppp)
            .or_else(|| (!exact_only).then(|| view.rect_to_screen(level.page_rect)))?;
        (at.is_finite() && at.intersect(rect).is_positive())
            .then(|| Piece { id: level.texture.id(), at, clip: rect, uv: full })
    });
    let before = background.len();
    append_cached_marks(background, marks_start, rect, levels);
    if background.len() > before && super::edge_trace_enabled() {
        log::info!(target: "tracedraw::edge_trace", "extreme cached marks ms={} clips={}",
            super::edge_trace_ms(), background.len() - before);
    }
}

#[test]
fn cached_marks_ignore_bitmap_and_merge_complementary_levels_once() {
    let rect = |x, y| Rect::from_min_max(pos2(x, 0.), pos2(y, 10.));
    let piece = |id, a, b| Piece {
        id: TextureId::Managed(id), at: rect(a, b), clip: rect(0., 100.),
        uv: Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.)),
    };
    let mut parts = vec![piece(0, 0., 100.), piece(1, 40., 60.)];
    let levels = [piece(2, 0., 50.), piece(3, 30., 100.), piece(4, 0., 100.)];
    let mut candidates = levels.into_iter();
    append_cached_marks(&mut parts, 1, rect(0., 100.), candidates.by_ref());
    assert_eq!(candidates.len(), 1);
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[2].clip, rect(0., 40.));
    assert_eq!(parts[3].clip, rect(60., 100.));
    let mut strips = Vec::new();
    append_cached_marks(&mut strips, 0, rect(0., 100.),
        (0..100).map(|i| piece(2, i as f32, i as f32 + 1.)));
    assert_eq!(strips.len(), MAX_MARK_CLIPS);
}

#[test]
fn cached_marks_fill_only_the_exposed_strip_before_the_plain_bitmap() {
    let rect = |x, y| Rect::from_min_max(pos2(x, 0.), pos2(y, 10.));
    let base = Piece {
        id: TextureId::Managed(1), at: rect(0., 100.), clip: rect(0., 100.),
        uv: Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
    };
    let mut parts = vec![Piece { at: rect(0., 40.), ..base }];
    fill_gaps(&mut parts, Piece { id: TextureId::Managed(2), at: rect(20., 70.), ..base });
    fill_gaps(&mut parts, Piece { id: TextureId::Managed(3), ..base });
    assert_eq!(parts.len(), 3);
    assert_eq!((parts[1].id, parts[1].clip), (TextureId::Managed(2), rect(40., 70.)));
    assert_eq!((parts[2].id, parts[2].clip), (TextureId::Managed(3), rect(70., 100.)));
}

// A reprojected texture can keep the map visible while the requested
// scale is queued, but must not become the saved front for that scale.
fn native_plane(layer: &Raster, primary: TextureId, view: &View, ppp: f32) -> bool {
    let key = if layer.texture.as_ref().is_some_and(|t| t.id() == primary) {
        layer.key.as_ref()
    } else {
        layer.levels.iter().find(|l| l.texture.id() == primary).map(|l| &l.key)
    };
    key.is_some_and(|k| k.zoom == view.zoom && k.ppp == ppp && !k.draft
        && layer.requested_picture.as_ref().is_some_and(|requested| k.same_but_view(requested, true)))
}

fn pending_plane(layer: &Raster, primary: TextureId, view: &View, ppp: f32) -> bool {
    layer.waiting_for_turn || (layer.job.is_some() && !native_plane(layer, primary, view, ppp))
}

// Give completed native strips priority over projected older pictures.
// Only subtract from the same plane. Transparent marks still need the
// bitmap below them, and must never be blended with their older copy.
fn native_coverage(
    layer: &Raster, pieces: &mut Vec<Piece>, view: &View, ppp: f32, viewport: Rect, primary: TextureId,
) -> Vec<Rect> {
    let start = pieces.len();
    let mut ready = native_strips(layer, pieces, view, ppp, viewport);
    // A stretched primary would hide native tiles before gap filling runs.
    if !native_plane(layer, primary, view, ppp) {
        let before = pieces.len();
        cached_marks(pieces, start, layer, view, ppp, viewport, true);
        ready.extend(pieces.iter().skip(before).map(|piece| piece.clip));
    }
    ready
}

// A split bitmap is still a valid background while its transparent marks
// are rendering. Subtract only native strips of the same plane from cached
// marks. The GPU suffix remains above both, never baked into either.
fn pending_marks(
    raster: &Raster, background: &mut Vec<Piece>, page: PageId, revision: u64,
    view: &View, ppp: f32, rect: Rect,
) {
    if raster.picture_failed || background.is_empty()
        || !raster.requested_picture.as_ref().is_some_and(|key| {
            key.page == page && key.revision == revision && key.zoom == view.zoom
                && key.ppp == ppp && !key.draft && key.preview.is_none() && key.focus.is_none()
        })
    {
        return;
    }
    let start = background.len();
    native_strips(raster, background, view, ppp, rect);
    // Do not project overview labels onto the sharp GPU plane.
    cached_marks(background, start, raster, view, ppp, rect, true);
}

fn native_strips(
    layer: &Raster, pieces: &mut Vec<Piece>, view: &View, ppp: f32, viewport: Rect,
) -> Vec<Rect> {
    let Some((id, at, bands)) = layer.incoming(view, ppp) else { return Vec::new() };
    let ready = opening_band_clips(viewport.intersect(at), true, None, bands);
    let uv = Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.));
    pieces.extend(ready.iter().map(|&clip| Piece { id, at, clip, uv }));
    ready
}

// Without a matching GPU front, a transparent vector band alone could
// erase the map. Only replace the file picture where the bitmap is ready.
fn opening_band_clips(
    viewport: Rect,
    has_front: bool,
    bitmap: Option<Rect>,
    bands: impl IntoIterator<Item = Rect>,
) -> Vec<Rect> {
    let limit = match (has_front, bitmap) {
        (true, _) => viewport,
        (false, Some(at)) => viewport.intersect(at),
        (false, None) => return Vec::new(),
    };
    let mut ready = Vec::new();
    for band in bands {
        let visible = band.intersect(limit);
        if visible.is_positive() {
            let fresh = crate::canvas::outside(visible, &ready);
            ready.extend(fresh);
        }
    }
    ready
}

#[test]
fn opening_bands_keep_uncovered_preview_until_the_front_arrives() {
    let strip = |l, r| Rect::from_min_max(pos2(l, 0.), pos2(r, 10.));
    let view = strip(0., 100.);
    let bands = [strip(0., 55.), strip(45., 90.)];
    assert!(opening_band_clips(view, false, None, bands).is_empty());
    let ready = opening_band_clips(view, false, Some(strip(15., 85.)), bands);
    assert_eq!(ready, vec![strip(15., 55.), strip(55., 85.)]);
    assert_eq!(crate::canvas::outside(view, &ready), vec![strip(0., 15.), strip(85., 100.)]);
    assert_eq!(opening_band_clips(view, true, None, [view]), vec![view]);
}

impl Frame {
    pub(crate) fn paint(
        self,
        painter: &Painter,
        viewport: Rect,
        opening: Option<(TextureId, Rect)>,
    ) -> bool {
        let painter = painter.with_clip_rect(viewport);
        if self.top.is_none() {
            if let Some((id, at)) = opening {
                let full = Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.));
                let ready = self
                    .early
                    .as_ref()
                    .map_or(&[][..], |(_, bands)| bands.as_slice());
                for clip in crate::canvas::outside(at.intersect(viewport), ready) {
                    painter
                        .with_clip_rect(clip)
                        .image(id, at, full, Color32::WHITE);
                }
                if let Some((top, bands)) = &self.early {
                    for &clip in bands {
                        let part = painter.with_clip_rect(clip);
                        for piece in &self.background {
                            if clip.intersects(piece.clip) {
                                part.with_clip_rect(piece.clip).image(
                                    piece.id,
                                    piece.at,
                                    piece.uv,
                                    Color32::WHITE,
                                );
                            }
                        }
                        if let Some(top) = top {
                            part.image(*top, self.at, full, Color32::WHITE);
                        }
                    }
                }
                return false;
            }
        }
        for piece in self.background {
            painter
                .with_clip_rect(piece.clip)
                .image(piece.id, piece.at, piece.uv, Color32::WHITE);
        }
        let full = Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.));
        if let Some(callback) = self.enlarged {
            painter.add(callback);
        } else if let Some(top) = self.top {
            painter.image(top, self.at, full, Color32::WHITE);
        } else {
            // The worker is still preparing its first scene. Do not start
            // another renderer just to display a loading indication.
            let center = viewport.center();
            let angle = painter.ctx().input(|i| i.time as f32 * 5.);
            let ink = Color32::from_gray(130);
            painter.circle_stroke(center, 9., egui::Stroke::new(1., ink));
            painter.circle_filled(center + egui::Vec2::angled(angle) * 9., 3., ink);
        }
        self.top.is_some()
    }
}

impl Frame {
    // Keep the old layers only outside native bands. Drawing a transparent
    // replacement over the old page would leave the moved object visible.
    fn reveal_move_bands(&mut self, old: &Self, viewport: Rect) {
        let Some((Some(top), bands)) = self.early.take() else {
            *self = old.clone();
            return;
        };
        let full = Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.));
        let mut pieces = Vec::new();
        let mut append = |frame: &Self, front: Option<TextureId>, clip: Rect| {
            for piece in &frame.background {
                let clip = clip.intersect(piece.clip);
                if clip.is_positive() {
                    pieces.push(Piece { clip, ..*piece });
                }
            }
            if let Some(id) = front {
                pieces.push(Piece { id, at: frame.at, uv: full, clip });
            }
        };
        for clip in crate::canvas::outside(viewport, &bands) {
            append(old, old.top, clip);
        }
        for clip in bands {
            append(self, Some(top), clip);
        }
        self.background = pieces;
    }
}

fn camera(view: &View, rect: Rect, ppp: f32) -> ViewTransform {
    let offset = (view.origin - rect.min) * ppp;
    ViewTransform {
        zoom: (view.zoom * ppp) as f64,
        origin_x: offset.x.round() as f64,
        origin_y: offset.y.round() as f64,
        stretch_y: 1.,
    }
}

// Each worker can return an older view. Reproject its picture into the
// same snapped screen coordinates as the other layer, including at high DPI.
fn project_front(view: &View, screen: Rect, ppp: f32, actual: ViewTransform, size: (u32, u32)) -> Rect {
    let source = Rect::from_min_size(screen.min, vec2(size.0 as f32, size.1 as f32) / ppp);
    project(view, source, ppp, actual)
}

fn project(view: &View, screen: Rect, ppp: f32, actual: ViewTransform) -> Rect {
    let now = camera(view, screen, ppp);
    let ratio = now.zoom / actual.zoom;
    let offset = vec2(
        (now.origin_x - actual.origin_x * ratio) as f32,
        (now.origin_y - actual.origin_y * ratio) as f32,
    );
    Rect::from_min_size(screen.min + offset / ppp, screen.size() * ratio as f32)
}

fn bitmap_rect(view: &View, screen: Rect, ppp: f32, r: tracedraw_core::geometry::Rect) -> Rect {
    let c = camera(view, screen, ppp);
    // Match the CPU renderer's snap_upright, including at fractional DPI.
    // Snapping just the camera leaves the far edge up to half a pixel
    // out of phase when the bitmap has a fractional device-pixel extent.
    let at = |x: f64, y: f64| {
        screen.min
            + vec2(
                (c.origin_x + x * c.zoom).round() as f32,
                (c.origin_y - y * c.zoom).round() as f32,
            ) / ppp
    };
    Rect::from_min_max(at(r.x0, r.y1), at(r.x1, r.y0))
}

// The GPU front and queues never cross revisions. The CPU grid can pass
// on numeric bounds after a translation, subject to worker revalidation.
// One prior change only. A worker may publish to its own successor,
// never to a later revision or back into the active scene.
type ReturnSlot = Arc<std::sync::OnceLock<ReturnFrame>>;

struct ReturnFrame {
    destination: std::sync::Weak<Document>,
    key: super::Key,
    area: tracedraw_core::geometry::Rect,
    change: Translation,
    patches: Vec<super::MovePatch>,
}

// Adjacent strips of an axial translation cover one exact rectangle.
// Only coalesce disjoint pieces when no undamaged pixel would be included.
fn compact_history_areas(areas: &mut Vec<[u32; 4]>) {
    if areas.len() < 2 { return; }
    let Some(bounds) = areas.iter().copied().reduce(|a, b| [
        a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3]),
    ]) else { return };
    let area = |a: &[u32; 4]| u64::from(a[2] - a[0]) * u64::from(a[3] - a[1]);
    if areas.iter().map(area).sum::<u64>() == area(&bounds) {
        areas.clear();
        areas.push(bounds);
    }
}

// Once the old history has a single owner, its premultiplied pixels
// can become the next inverse patch in place, including transparent edges.
fn exchange_history(
    image: &mut egui::ColorImage, patches: &mut [super::MovePatch],
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<()> {
    let [w, h] = image.size;
    for patch in patches {
        let [x, y] = patch.at;
        let [pw, ph] = patch.pixels.size;
        if pw == 0 || ph == 0 || x.checked_add(pw)? > w || y.checked_add(ph)? > h
            || patch.pixels.pixels.len() != pw.checked_mul(ph)?
        {
            return None;
        }
        for (row, src) in patch.pixels.pixels.chunks_exact_mut(pw).enumerate() {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) { return None; }
            let from = (y + row).checked_mul(w)?.checked_add(x)?;
            image.pixels.get_mut(from..from.checked_add(pw)?)?.swap_with_slice(src);
        }
    }
    Some(())
}

#[derive(Clone)]
struct Translation {
    location: (usize, usize, tracedraw_core::ShapeId),
    from: super::Affine,
    to: super::Affine,
    damage: [tracedraw_core::geometry::Rect; 2],
}

#[derive(Clone)]
pub(super) struct UnderlaySeed {
    // The certified path stores the previous identity without keeping
    // its geometry alive. doc then owns the matching destination.
    certified: Option<(std::sync::Weak<Document>, Translation)>,
    crop: Option<[u32; 4]>,
    grid: Option<tracedraw_render::DamageGrid>,
    stationary: Option<Arc<PendingStationary>>,
    incoming: ReturnSlot,
    outgoing: ReturnSlot,
    doc: Arc<Document>,
    key: super::Key,
    area: tracedraw_core::geometry::Rect,
    pixels: Arc<egui::ColorImage>,
}

impl UnderlaySeed {
    fn take(old: &mut Direct, source: Source) -> Option<Self> {
        if old.source.revision.checked_add(1) != Some(source.revision)
            || (Source { revision: source.revision, ..old.source }) != source
            || old.startup.is_some() || old.cpu_only
        {
            return None;
        }
        let doc = old.canvas.underlay()?.clone();
        let raster = old.background.select(&doc, false, |_| false);
        let (key, pixels) = raster.move_seed.as_ref()?;
        let texture = raster.texture.as_ref()?;
        if key.page != source.page || key.revision != old.source.revision
            || raster.key.as_ref() != Some(key) || !raster.extreme_underlay
            || raster.job.is_some() || raster.picture_failed || raster.composite_pan.is_some()
            || !raster.pan_fragments.is_empty() || raster.pan_texture.matches(texture.id())
            || texture.size() != pixels.size || pixels.size != [key.size.0 as usize, key.size.1 as usize]
            || raster.pan_pixels.as_ref().is_some_and(|(_, stable)| *stable)
        {
            return None;
        }
        Some(Self {
            certified: None,
            grid: raster.progressive_page.as_ref().filter(|p| p.matches(&doc, key.page))
                .and_then(|p| p.damage_grid()),
            doc, key: key.clone(), area: raster.page_rect?, pixels: pixels.clone(), crop: None,
            // A provisional handoff can be deferred. Keep the slot alive for
            // the retry and read it only when the damage worker needs it.
            stationary: old.stationary.clone(),
            incoming: old.undo_pixels.clone(), outgoing: Default::default(),
        })
    }

    pub(super) fn matches(&mut self, next: &super::Key, area: tracedraw_core::geometry::Rect) -> bool {
        let mut expected = self.key.clone();
        expected.revision = next.revision;
        expected.size = next.size;
        if self.key.revision.checked_add(1) != Some(next.revision) || expected != *next {
            return false;
        }
        if self.key.size == next.size {
            return self.area == area;
        }
        // Key offsets exclude the render margin. Only the snapped picture
        // origin and extent change when the cold viewport drops that margin.
        let (w, h) = self.key.size;
        let (nw, nh) = next.size;
        let pad = w.saturating_sub(nw) / 2;
        let scale = f64::from(next.zoom * next.ppp);
        if pad == 0 || pad > 256 || nw == 0 || nh == 0
            || w.checked_sub(2 * pad) != Some(nw) || h.checked_sub(2 * pad) != Some(nh)
            || !scale.is_finite() || scale <= 0.0
        {
            return false;
        }
        let x = (-area.x0 * scale).round();
        let y = (area.y1 * scale).round();
        let bounds = |m: u32, width: u32, height: u32| {
            let ox = x + f64::from(m);
            let oy = y + f64::from(m);
            tracedraw_core::geometry::Rect::new(
                -ox / scale, (oy - f64::from(height)) / scale,
                (f64::from(width) - ox) / scale, oy / scale,
            )
        };
        if !x.is_finite() || !y.is_finite()
            || x != f64::from(next.offset.x * next.ppp).round()
            || y != f64::from(next.offset.y * next.ppp).round()
            || bounds(0, nw, nh) != area
            || bounds(pad, w, h) != self.area
        {
            return false;
        }
        self.crop = Some([pad, pad, w - pad, h - pad]);
        self.key.size = next.size;
        self.area = area;
        true
    }

    pub(super) fn patch(
        mut self, doc: &Arc<Document>, opts: &super::RenderOptions,
        prepared: Option<&tracedraw_render::ProgressivePage>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<egui::ColorImage> {
        if let Some(crop) = self.crop {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) { return None; }
            let image = super::crop_pan_viewport(&self.pixels, crop)?;
            if super::edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace",
                    "underlay crop from={:?} to={:?}", self.pixels.size, image.size);
            }
            self.pixels = Arc::new(image);
        }
        self.update(doc, opts, cancel, prepared).map(|(image, mode)| {
            if super::edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace", "underlay reuse mode={mode}");
            }
            image
        })
    }

    fn update(
        self, doc: &Arc<Document>, opts: &super::RenderOptions,
        cancel: &std::sync::atomic::AtomicBool, prepared: Option<&tracedraw_render::ProgressivePage>,
    ) -> Option<(egui::ColorImage, &'static str)> {
        use std::sync::atomic::Ordering;
        if cancel.load(Ordering::Relaxed) { return None; }
        let (source, change) = if let Some(proof) = self.certified {
            if !Arc::ptr_eq(&self.doc, doc) || opts.wireframe { return None; }
            proof
        } else {
            if Arc::ptr_eq(&self.doc, doc) {
                return Some((Arc::unwrap_or_clone(self.pixels), "unchanged"));
            }
            match translation_candidate(&self.doc, doc, self.key.page, !opts.wireframe) {
                Some(change) => (Arc::downgrade(&self.doc), change?),
                None if self.doc == *doc => {
                    return Some((Arc::unwrap_or_clone(self.pixels), "unchanged"));
                }
                None => return None,
            }
        };
        if cancel.load(Ordering::Relaxed) { return None; }
        if let (Some(previous), Some(next)) = (self.grid, prepared.filter(|p| p.matches(doc, self.key.page))) {
            next.reuse_damage_grid(previous);
        }
        let mut incoming = self.incoming;
        let reverse = incoming.get().is_some_and(|prior| {
            prior.destination.ptr_eq(&source)
                && prior.key.revision.checked_add(1) == Some(self.key.revision)
                && prior.key.same_but_revision(&self.key) && prior.area == self.area
                && prior.change.location == change.location
                && prior.change.to == change.from && prior.change.from == change.to
        });
        let location = change.location;
        let damage = change.damage;
        let page = self.key.page;
        let pixels = self.pixels;
        if reverse {
            if let Some(prior) = Arc::get_mut(&mut incoming).and_then(|slot| slot.get_mut()) {
                let mut image = Arc::unwrap_or_clone(pixels);
                exchange_history(&mut image, &mut prior.patches, cancel)?;
                if cancel.load(Ordering::Relaxed) { return None; }
                let _ = self.outgoing.set(ReturnFrame {
                    destination: Arc::downgrade(doc),
                    key: self.key, area: self.area, change,
                    patches: std::mem::take(&mut prior.patches),
                });
                return Some((image, "reverse"));
            }
        }
        let mut areas = super::disjoint_move_areas(opts, damage)?;
        compact_history_areas(&mut areas);
        // Store only pixels that this move can replace. The previous and next
        // bounds include painted effects, and their overlap is captured once.
        // Failure to allocate optional history must not fail the current draw.
        let saved = areas.iter().map(|&rect| {
            Some(super::MovePatch {
                at: [rect[0] as usize, rect[1] as usize],
                pixels: super::crop_pan_viewport(&pixels, rect)?,
            })
        }).collect::<Option<Vec<_>>>();
        let finish = |image, mode: &'static str| {
            if cancel.load(Ordering::Relaxed) { return None; }
            if let Some(patches) = saved {
                let _ = self.outgoing.set(ReturnFrame {
                    destination: Arc::downgrade(doc),
                    key: self.key, area: self.area, change, patches,
                });
            }
            Some((image, mode))
        };
        let mut image = Arc::unwrap_or_clone(pixels);
        if reverse {
            let prior = incoming.get()?;
            // Replace premultiplied pixels, including zero alpha. Compositing
            // them again would leave trails at soft edges and old shadows.
            super::apply_move_patches(&mut image, &prior.patches)?;
            return finish(image, "reverse");
        }
        if areas.is_empty() { return finish(image, "offscreen"); }
        let start = areas.iter().map(|a| a[1]).min()?;
        let end = areas.iter().map(|a| a[3]).max()?;
        let left = areas.iter().map(|a| a[0]).min()?;
        let right = areas.iter().map(|a| a[2]).max()?;
        let touched = areas.iter().map(|a| u64::from(a[2] - a[0]) * u64::from(a[3] - a[1])).sum::<u64>();
        // Avoid allocating a mostly empty rectangle for a long diagonal move.
        // Nearby regions share the page search and overlapping effect halos.
        let envelope = u64::from(right - left) * u64::from(end - start);
        let batch = if envelope > touched.saturating_mul(4) { 1 } else { areas.len() };
        let [w, h] = image.size;
        // No wait on the UI or worker. A return patch above has priority.
        let ready = self.stationary.as_ref().and_then(|slot| slot.ready.get());
        let stationary = ready.and_then(|base| base.translated(&source, doc, location, opts, cancel));
        if super::edge_trace_enabled() {
            let state = match (&self.stationary, ready, &stationary) {
                (None, _, _) => "absent",
                (_, None, _) => "pending_or_failed",
                (_, _, None) => "rejected",
                _ => "used",
            };
            log::info!(target: "tracedraw::edge_trace",
                "stationary commit state={state} location={location:?} size={}x{} paper={} view={:?}",
                opts.width, opts.height, opts.paper, opts.view);
        }
        for regions in areas.chunks(batch) {
            let rendered;
            let (tile, ox, oy) = if let Some(tile) = &stationary {
                (tile, 0, 0)
            } else {
                rendered = tracedraw_render::render_underlay_tile(doc, page, opts, regions, cancel, prepared)?;
                (&rendered, regions.iter().map(|a| a[0]).min()?, regions.iter().map(|a| a[1]).min()?)
            };
            let stride = tile.width() as usize;
            for &[x, y, r, b] in regions {
                if r as usize > w || b as usize > h { return None; }
                let width = (r - x) as usize;
                for line in y..b {
                    if cancel.load(Ordering::Relaxed) { return None; }
                    let src = ((line - oy) as usize * stride + (x - ox) as usize) * 4;
                    let at = (line as usize).checked_mul(w)?.checked_add(x as usize)?;
                    let dst = image.pixels.get_mut(at..at.checked_add(width)?)?;
                    // Both surfaces store premultiplied RGBA. Copy into the
                    // private seed, never composite a second time over it.
                    bytemuck::cast_slice_mut::<egui::Color32, u8>(dst)
                        .copy_from_slice(tile.data().get(src..src + width * 4)?);
                }
            }
        }
        if super::edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace",
                "underlay partial touched={touched} pixels={} rows={start}..{end}", image.pixels.len());
        }
        finish(image, if stationary.is_some() { "stationary" } else { "partial" })
    }
}

#[cfg(test)]
fn single_translation(
    old: &Document, new: &Document, page: PageId, tight: bool,
) -> Option<Translation> {
    translation_candidate(old, new, page, tight).flatten()
}

// None means no visible transform difference was found. Only in that case
// can a separately allocated but equal document reuse the whole image.
fn translation_candidate(
    old: &Document, new: &Document, page: PageId, tight: bool,
) -> Option<Option<Translation>> {
    let before = old.page(page).ok()?;
    let after = new.page(page).ok()?;
    let (layer, index, from, to, id) = before.layers.iter().zip(&after.layers).enumerate()
        .find_map(|(layer, (a, b))| {
            if !a.visible || !b.visible { return None; }
            a.shapes.iter().zip(&b.shapes).enumerate().find_map(|(index, (x, y))| {
                (x.visible && y.visible && x.transform != y.transform).then_some((layer, index, x.transform, y.transform, x.id))
            })
        })?;
    let [_, _, _, _, x, y] = from.as_coeffs();
    let [_, _, _, _, u, v] = to.as_coeffs();
    let shift = super::Affine::translate((u - x, v - y));
    if !(u - x).is_finite() || !(v - y).is_finite() || shift * from != to
        || !old.equal_except_transform(new, page, layer, index)
    {
        return Some(None);
    }
    // The exhaustive comparison above covers the entire document except
    // this transform. Check dynamic dependencies once, including masters,
    // without comparing siblings again or cloning a moved group.
    let mut found = false;
    for l in old.layers_for_page(page).ok()? {
        for shape in &l.shapes {
            if shape.holds_toc() { return Some(None); }
            if shape.id == id {
                if found || shape.wrap_text || shape.page_number.is_some() {
                    return Some(None);
                }
                found = true;
            }
        }
    }
    if !found { return Some(None); }
    Some(super::validated_translation_damage(old, new, id, tight).map(|damage| {
        Translation { location: (layer, index, id), from, to, damage }
    }))
}

#[cfg(test)]
fn test_seed(
    doc: Arc<Document>, pixels: Arc<egui::ColorImage>, page: PageId, revision: u64,
) -> UnderlaySeed {
    let [w, h] = pixels.size;
    UnderlaySeed {
        certified: None, doc, pixels, stationary: None, crop: None, grid: None, incoming: Default::default(), outgoing: Default::default(),
        area: tracedraw_core::geometry::Rect::new(0., 0., w as f64, h as f64),
        key: super::Key {
            page, revision, zoom: 1., ppp: 1., size: (w as u32, h as u32),
            offset: vec2(0., 0.), draft: false,
            quality: super::ViewQuality::current(false, false, false),
            preview: None, focus: None, pixels: None, wireframe: false,
            simulate_overprints: false, complex_effects: false, proof: false,
        },
    }
}

#[test]
fn move_history_preserves_gaps_and_exchanges_alpha_in_place() {
    let mut areas = vec![[0, 0, 2, 2], [2, 0, 3, 2]];
    compact_history_areas(&mut areas);
    assert_eq!(areas, vec![[0, 0, 3, 2]]);
    let mut diagonal = vec![[0, 0, 2, 2], [2, 1, 3, 2]];
    compact_history_areas(&mut diagonal);
    assert_eq!(diagonal.len(), 2);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut image = egui::ColorImage::filled([4, 3], egui::Color32::WHITE);
    let mut patches = [super::MovePatch {
        at: [1, 1], pixels: egui::ColorImage::filled([2, 2], egui::Color32::TRANSPARENT),
    }];
    let ptr = patches[0].pixels.pixels.as_ptr();
    exchange_history(&mut image, &mut patches, &stop).unwrap();
    assert_eq!(image.pixels[5], egui::Color32::TRANSPARENT);
    assert_eq!(image.pixels[4], egui::Color32::WHITE);
    assert_eq!(patches[0].pixels.pixels.as_ptr(), ptr);
    exchange_history(&mut image, &mut patches, &stop).unwrap();
    assert!(image.pixels.iter().all(|&p| p == egui::Color32::WHITE));
}

#[test]
fn underlay_drops_only_exact_device_pixel_margins_on_the_worker() {
    use tracedraw_core::geometry::{Rect as BoxMm, Size};
    let doc = Arc::new(Document::new("crop", Size::new(20., 20.)));
    let mut image = egui::ColorImage::filled([1169, 677], egui::Color32::WHITE);
    image[(30, 30)] = egui::Color32::RED;
    image[(1138, 646)] = egui::Color32::BLUE;
    let mut source = test_seed(doc.clone(), Arc::new(image), doc.pages[0].id, 1);
    source.key.offset = vec2(12., 400.);
    source.key.zoom = 477.5;
    let z = f64::from(source.key.zoom);
    source.area = BoxMm::new(-42. / z, -247. / z, 1127. / z, 430. / z);
    let next = super::Key { revision: 2, size: (1109, 617), ..source.key.clone() };
    let area = BoxMm::new(-12. / z, -217. / z, 1097. / z, 400. / z);
    let mut job = source.clone();
    assert!(!job.matches(&next, BoxMm::new(-11. / z, -217. / z, 1098. / z, 400. / z)));
    assert!(!job.matches(&super::Key { revision: 3, ..next.clone() }, area));
    assert!(!job.matches(&super::Key { offset: vec2(12.25, 400.), ..next.clone() }, area));
    assert!(!job.matches(&super::Key { wireframe: true, ..next.clone() }, area));
    assert!(!job.matches(&super::Key { size: (1108, 617), ..next.clone() }, area));
    assert!(job.matches(&next, area));
    assert!(Arc::ptr_eq(&source.pixels, &job.pixels));
    let opts = super::RenderOptions {
        width: 1109, height: 617,
        view: ViewTransform { zoom: z, origin_x: 12., origin_y: 400., stretch_y: 1. },
        ..Default::default()
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let cancelled = std::sync::atomic::AtomicBool::new(true);
    assert!(job.clone().patch(&doc, &opts, None, &cancelled).is_none());
    let result = job.patch(&doc, &opts, None, &cancel).unwrap();
    assert_eq!(result.size, [1109, 617]);
    assert_eq!(result[(0, 0)], egui::Color32::RED);
    assert_eq!(result[(1108, 616)], egui::Color32::BLUE);
    assert_eq!(source.pixels.size, [1169, 677]);
}

#[test]
fn close_up_underlay_reuses_only_exact_reverse_moves() {
    use tracedraw_core::{Color, Fill, Shape, ShapeId, ShapeKind, geometry::{Rect as BoxMm, Size}};
    let polygon = |id, x, opacity| {
        let mut shape = Shape::new(ShapeId(id), ShapeKind::Polygon {
            rect: BoxMm::new(x, 0., x + 1.8, 1.1), points: 5, sharpness: 0.,
            complex: None, bend: 0., twist: 0.,
        });
        shape.stroke = None;
        shape.fill = Fill::Solid(Color::Gray { v: 0.3 });
        shape.opacity = opacity;
        shape
    };
    for (kind, zoom) in [
        (ShapeKind::Rect { rect: BoxMm::new(0., 0., 2.25, 0.47), radius: 0.24, corners: None }, 477.5),
        (ShapeKind::Group { children: vec![polygon(43, 0., 1.), polygon(44, 3.5, 0.78)] }, 207.44033813476563),
    ] {
        let mut old = Document::new("close up", Size::new(20., 20.));
        let page = old.pages[0].id;
        let mut shape = Shape::new(ShapeId(42), kind);
        shape.stroke = None;
        shape.fill = Fill::Solid(Color::Gray { v: 0.2 });
        old.pages[0].layers[0].shapes.push(shape);
        let mut new = old.clone();
        new.pages[0].layers[0].shapes[0].transform_by(super::Affine::translate((0.1, 0.)));
        let opts = super::RenderOptions {
            width: 1109, height: 617,
            view: ViewTransform { zoom, origin_x: 12., origin_y: 400., stretch_y: 1. },
            ..Default::default()
        };
        let render = |doc: &Document| {
            super::to_image(&tracedraw_render::render_page(doc, page, &opts).unwrap(), None)
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let pixels = Arc::new(render(&old));
        let old = Arc::new(old);
        let new = Arc::new(new);
        let conservative = single_translation(&old, &new, page, false).unwrap();
        assert!(super::move_patches(&new, page, &opts, conservative.damage, None, &cancel, None).is_none());
        let first = test_seed(old.clone(), pixels.clone(), page, 1);
        let mut cpu = first.key.clone();
        cpu.quality.transparent_base = true;
        cpu.size = (1169, 677);
        cpu.ppp = 1.25;
        cpu.zoom = zoom as f32 / cpu.ppp;
        cpu.offset = vec2(12., 400.) / cpu.ppp;
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, vec2(1109., 617.) / cpu.ppp);
        let mut drag = cpu.clone();
        drag.size = (1241, 749);
        let camera = stationary_options(&cpu, &drag, viewport, None).unwrap();
        assert_eq!(camera.view, opts.view);
        let panned = View { origin: pos2(20. / cpu.ppp, 403. / cpu.ppp), zoom: cpu.zoom };
        let live = stationary_options(&cpu, &drag, viewport, Some((panned, viewport, 0.))).unwrap();
        assert_eq!((live.view.origin_x, live.view.origin_y), (20., 403.));
        assert_eq!((camera.width, camera.height), (1109, 617));
        assert!(!camera.paper);
        drag.revision += 1;
        assert!(stationary_options(&cpu, &drag, viewport, None).is_none());
        cpu.quality.transparent_base = false;
        assert!(stationary_options(&cpu, &drag, viewport, None).is_none());
        drag.revision = cpu.revision;
        // Fractional UI edges, a 30-pixel CPU margin and a larger drag
        // margin must yield exactly the committed unpadded viewport.
        let fractional = Rect::from_min_max(pos2(0.2, 0.2), pos2(886.88, 493.28));
        let paper = stationary_options(&cpu, &drag, fractional, None).unwrap();
        assert_eq!((paper.width, paper.height), (1109, 617));
        assert_ne!((fractional.width() * cpu.ppp).round() as u32, paper.width);
        assert!(paper.paper);
        assert_eq!(paper.view, camera.view);
        let on_paper = |doc: &Document| {
            super::to_image(&tracedraw_render::render_page(doc, page, &paper).unwrap(), None)
        };
        let mut opaque = test_seed(old.clone(), Arc::new(on_paper(&old)), page, cpu.revision);
        let slot = Arc::new(PendingStationary::default());
        opaque.stationary = Some(slot.clone());
        // A speculative handoff dropped before publication must not cancel
        // the final consumer. Publish after the final seed has been cloned.
        let worker = opaque.clone();
        drop(opaque);
        assert!(!slot.cancel.load(std::sync::atomic::Ordering::Relaxed));
        let base = tracedraw_render::StationaryUnderlay::prepare(
            &old, page, &paper, ShapeId(42), &cancel, None,
        ).unwrap();
        assert!(slot.ready.set(Arc::new(base)).is_ok());
        let (placed, path) = worker.update(&new, &paper, &cancel, None).unwrap();
        assert_eq!(path, "stationary");
        assert!(placed.pixels == on_paper(&new).pixels);
        cpu.draft = true;
        assert!(stationary_options(&cpu, &drag, viewport, None).is_none());
        let history = first.outgoing.clone();
        let prepared = tracedraw_render::ProgressivePage::new(new.clone(), page);
        // A drag worker sees the transparent lower snapshot. The final
        // placement can differ from the nearest preview pixel.
        let base = tracedraw_render::StationaryUnderlay::prepare(
            &old, page, &opts, ShapeId(42), &cancel, None,
        ).unwrap();
        let mut fast = first.clone();
        let slot = Arc::new(PendingStationary::default());
        assert!(slot.ready.set(Arc::new(base)).is_ok());
        fast.stationary = Some(slot);
        let (placed, path) = fast.update(&new, &opts, &cancel, Some(&prepared)).unwrap();
        assert_eq!(path, "stationary");
        assert_eq!(placed.pixels, render(&new).pixels);
        let rows = tracedraw_render::render_underlay_rows(
            &new, page, &opts, (171, 404), &cancel, Some(&prepared),
        ).unwrap();
        let full = render(&new);
        assert!(super::to_image(&rows, None).pixels == full.pixels[171 * 1109..404 * 1109]);
        let (moved, mode) = first.update(&new, &opts, &cancel, Some(&prepared)).unwrap();
        assert_eq!(mode, "partial");
        assert!(moved.pixels == full.pixels);
        let moved = Arc::new(moved);
        let undo = || {
            let mut seed = test_seed(new.clone(), moved.clone(), page, 2);
            seed.incoming = history.clone();
            seed
        };
        let certified = || {
            let mut seed = undo();
            let change = single_translation(&new, &old, page, true).unwrap();
            seed.certified = Some((Arc::downgrade(&new), change));
            seed.doc = old.clone();
            seed
        };
        let (restored, mode) = certified().update(&old, &opts, &cancel, None).unwrap();
        assert_eq!(mode, "reverse");
        assert!(restored.pixels == pixels.pixels);
        let unrelated_copy = Arc::new((*old).clone());
        assert!(certified().update(&unrelated_copy, &opts, &cancel, None).is_none());
        // The same key and inverse transform can occur on a different snapshot.
        let mut unrelated = undo();
        let mut other_old = old.clone();
        let background = Fill::Solid(Color::Gray { v: 0.7 });
        Arc::make_mut(&mut other_old).pages[0].background = Some(background.clone());
        Arc::make_mut(&mut unrelated.doc).pages[0].background = Some(background);
        unrelated.pixels = Arc::new(render(&unrelated.doc));
        let (patched, mode) = unrelated.update(&other_old, &opts, &cancel, None).unwrap();
        assert_eq!(mode, "partial");
        assert_eq!(patched.pixels, render(&other_old).pixels);

        let mut different = undo();
        different.key.offset.x += 1.;
        assert_eq!(different.update(&old, &opts, &cancel, None).unwrap().1, "partial");
        let undo = undo();
        let reverse = undo.outgoing.clone();
        let (restored, mode) = undo.update(&old, &opts, &cancel, None).unwrap();
        assert_eq!(mode, "reverse");
        assert!(restored.pixels == pixels.pixels);
        let mut redo = test_seed(old.clone(), Arc::new(restored), page, 3);
        redo.incoming = reverse;
        let (again, mode) = redo.update(&new, &opts, &cancel, None).unwrap();
        assert_eq!(mode, "reverse");
        assert!(again.pixels == moved.pixels);
        let same = test_seed(old.clone(), pixels, page, 5);
        assert_eq!(same.update(&old, &opts, &cancel, None).unwrap().1, "unchanged");
    }
}

#[test]
fn underlay_requires_one_translation_and_identical_background() {
    use tracedraw_core::{Color, Fill, Shape, ShapeId, ShapeKind, geometry::Size};
    let mut old = Document::new("move", Size::new(100., 100.));
    let page = old.pages[0].id;
    let mut shape = Shape::new(ShapeId(42), ShapeKind::Rect {
        rect: tracedraw_core::geometry::Rect::new(10., 20., 17., 25.),
        radius: 0., corners: None,
    });
    shape.fill = Fill::Solid(Color::Gray { v: 0.2 });
    shape.stroke = None;
    old.pages[0].layers[0].shapes.push(shape);
    let mut new = old.clone();
    new.pages[0].layers[0].shapes[0].transform_by(super::Affine::translate((1., 0.)));
    assert!(single_translation(&old, &new, page, true).is_some());
    assert!(translation_candidate(&old, &old.clone(), page, true).is_none());
    let mut wrapped = old.clone();
    wrapped.pages[0].layers[0].shapes[0].wrap_text = true;
    let mut moved = new.clone();
    moved.pages[0].layers[0].shapes[0].wrap_text = true;
    assert!(matches!(translation_candidate(&wrapped, &moved, page, true), Some(None)));
    let opts = super::RenderOptions {
        width: 100, height: 100,
        view: super::ViewTransform { zoom: 1., origin_x: 0., origin_y: 100., stretch_y: 1. },
        ..Default::default()
    };
    let render = |doc: &Document| {
        super::to_image(&tracedraw_render::render_page(doc, page, &opts).unwrap(), None)
    };
    let snapshot = Arc::new(old.clone());
    let pixels = Arc::new(render(&old));
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let seed = test_seed(snapshot.clone(), pixels.clone(), page, 1);
    let history = seed.outgoing.clone();
    let destination = Arc::new(new.clone());
    let (patched, mode) = seed.update(&destination, &opts, &cancel, None)
        .expect("the previous frame still owns both snapshots");
    assert_eq!(mode, "partial");
    assert_eq!(patched.pixels, render(&new).pixels);
    assert_eq!(pixels.pixels, render(&old).pixels);
    let patches = &history.get().unwrap().patches;
    let saved = patches.iter().map(|p| p.pixels.pixels.len()).sum::<usize>();
    assert!(saved > 0 && saved < pixels.pixels.len() / 4);
    let mut undo = test_seed(destination, Arc::new(patched), page, 2);
    undo.incoming = history;
    let (restored, mode) = undo.update(&snapshot, &opts, &cancel, None).unwrap();
    assert_eq!(mode, "reverse");
    assert_eq!(restored.pixels, pixels.pixels);
    assert!(*snapshot == old);
    new.pages[0].background = Some(Fill::Solid(Color::Gray { v: 0.4 }));
    assert!(single_translation(&old, &new, page, true).is_none());
    new.pages[0].background = None;
    new.pages[0].layers[0].shapes[0].opacity = 0.5;
    assert!(!old.equal_except_transform(&new, page, 0, 0));
    new.pages[0].layers[0].shapes[0].opacity = old.pages[0].layers[0].shapes[0].opacity;
    new.pages[0].layers[0].shapes[0].transform_by(super::Affine::scale(2.));
    assert!(single_translation(&old, &new, page, true).is_none());
}

// While the worker switches from windowed detail back to a known
// resident mip, the previous front still advertises a CPU window.
// Never start a second renderer for a mip already bound as the overview.
fn returning_mip(
    previous: Option<(TextureId, f64)>,
    overview: TextureId,
    desired: f64,
    front: f64,
) -> bool {
    desired != front && previous == Some((overview, desired))
}

#[test]
fn returning_mip_requires_a_live_registration_and_the_exact_device_scale() {
    let id = TextureId::User(3);
    let previous = Some((id, 0.5));
    assert!(returning_mip(previous, id, 0.5, 8.0));
    assert!(!returning_mip(previous, TextureId::User(4), 0.5, 8.0));
    assert!(!returning_mip(previous, id, 0.51, 8.0));
    assert!(!returning_mip(previous, id, 0.5, 0.5));
    assert!(!returning_mip(None, id, 0.5, 8.0));
}

#[test]
fn transferred_bitmap_matches_only_the_original_window() {
    let doc = Arc::new(Document::new("window", tracedraw_core::geometry::Size::new(10., 10.)));
    let mut old = Direct::new(Source {
        sampling: (true, false), instance: 1, page: PageId(1), revision: 1, complex_effects: false,
    });
    assert!(!old.matches_window(&doc));
    old.transferred_window = Arc::downgrade(&doc);
    assert!(old.matches_window(&doc));
    assert!(!old.matches_window(&Arc::new((*doc).clone())));
    assert_eq!(Arc::strong_count(&doc), 1);
}

// A keyboard nudge bypasses the drag worker. Speculate only once for a
// settled single selection (a group also has one root), never during motion.
struct IdleMove {
    target: tracedraw_core::ShapeId,
    key: super::Key,
    viewport: Rect,
    camera: ViewTransform,
    since: Instant,
}

const MOVE_DWELL: Duration = Duration::from_millis(350);

fn remaining_dwell(start: Instant, now: Instant) -> Option<Duration> {
    MOVE_DWELL.checked_sub(now.saturating_duration_since(start)).filter(|d| !d.is_zero())
}

#[test]
fn idle_move_waits_for_stable_selection() {
    let start = Instant::now();
    assert_eq!(remaining_dwell(start, start), Some(MOVE_DWELL));
    assert_eq!(remaining_dwell(start, start + MOVE_DWELL), None);
    assert_eq!(remaining_dwell(start, start + MOVE_DWELL * 2), None);
}

#[derive(Default)]
struct PendingStationary {
    ready: Arc<std::sync::OnceLock<Arc<tracedraw_render::StationaryUnderlay>>>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for PendingStationary {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

// A CPU seed includes its render margin in size but not in offset.
// Rebuild the unpadded camera without requiring a presented GPU frame.
fn stationary_options(
    seed: &super::Key, drag: &super::Key, rect: Rect, sample: Option<(View, Rect, f64)>,
) -> Option<super::RenderOptions> {
    if seed.page != drag.page || seed.revision != drag.revision || seed.draft
        || seed.zoom != drag.zoom || seed.ppp != drag.ppp || seed.complex_effects != drag.complex_effects
        || seed.wireframe || seed.simulate_overprints || seed.proof || seed.pixels.is_some()
        || seed.focus.is_some() || seed.preview.is_some() || !seed.ppp.is_finite() || seed.ppp <= 0.
    {
        return None;
    }
    // Match Raster::texture and Direct::frame. Rounding the extent alone
    // loses edge pixels when the logical viewport starts between pixels.
    let viewport = whole_device_pixels(rect, seed.ppp);
    let size = viewport.size() * seed.ppp;
    let (width, height) = (size.x.round() as u32, size.y.round() as u32);
    if width > seed.size.0 || height > seed.size.1
        || !(1..=1024 * 1024).contains(&(u64::from(width) * u64::from(height)))
    {
        return None;
    }
    // A biased or reused sheet can have a different origin from the live drag.
    let offset = sample.filter(|(view, area, _)| view.zoom == seed.zoom && *area == viewport)
        .map_or(seed.offset, |(view, area, _)| view.origin - area.min) * seed.ppp;
    Some(super::RenderOptions {
        on_screen: true,
        // The drag overlay and the cached CPU surface can have different
        // backgrounds. Match the surface that will receive the patch.
        width, height, paper: !seed.quality.transparent_base,
        view: ViewTransform {
            zoom: (seed.zoom * seed.ppp) as f64, origin_x: offset.x.round() as f64,
            origin_y: offset.y.round() as f64, stretch_y: 1.,
        },
        complex_effects: seed.complex_effects, smooth_bitmaps: seed.quality.smooth_bitmaps,
        draft_quality: Some(seed.quality.draft), ..Default::default()
    })
}

impl Direct {
    // The ordinary drag image contains the bitmap and GPU suffix. Use its
    // worker after publication, but only the exact CPU snapshot.
    pub(super) fn stationary_task(
        &mut self, key: &super::Key, ids: &[tracedraw_core::ShapeId],
    ) -> Option<impl FnOnce() + Send + 'static> {
        let &[id] = ids else { return None };
        let trace = super::edge_trace_enabled();
        let rejected = |why: &str| {
            if trace {
                log::info!(target: "tracedraw::edge_trace", "stationary skip id={id:?} reason={why}");
            }
        };
        if self.source.page != key.page || self.source.revision != key.revision
            || self.source.complex_effects != key.complex_effects || self.cpu_only
        {
            rejected("source");
            return None;
        }
        // Compare the previous display gates with the actual CPU seed.
        let old_gate = match self.last.as_ref() {
            None => "last",
            Some((v, _, scale, _)) if *scale != key.ppp || v.zoom != key.zoom => "camera",
            _ if self.startup.is_some() => "startup",
            _ if self.canvas.bitmap().is_none() && self.canvas.bitmap_window().is_none() => "bitmap",
            _ => "pass",
        };
        if trace {
            log::info!(target: "tracedraw::edge_trace", "stationary candidate id={id:?} old_gate={old_gate}");
        }
        let doc = self.canvas.underlay().or_else(|| { rejected("underlay"); None })?;
        let raster = self.background.select(doc, true, |_| false);
        Self::prepare_stationary(&mut self.stationary, &mut self.idle_move, raster, doc, key, id, None)
    }

    fn prepare_stationary(
        slot: &mut Option<Arc<PendingStationary>>, idle: &mut Option<IdleMove>,
        raster: &Raster, doc: &Arc<Document>, key: &super::Key,
        id: tracedraw_core::ShapeId, background: Option<&Context>,
    ) -> Option<impl FnOnce() + Send + 'static> {
        let trace = super::edge_trace_enabled() && background.is_none();
        let rejected = |why: &str| {
            if trace {
                log::info!(target: "tracedraw::edge_trace", "stationary skip id={id:?} reason={why}");
            }
        };
        let page = key.page;
        let (seed, _) = raster.move_seed.as_ref().or_else(|| { rejected("seed"); None })?;
        if raster.key.as_ref() != Some(seed) || !raster.extreme_underlay
            || raster.picture_failed || raster.job.is_some()
        {
            rejected("pending");
            return None;
        }
        let rect = raster.main_viewport.or_else(|| { rejected("viewport"); None })?;
        let Some(opts) = stationary_options(seed, key, rect, raster.pan_sample) else {
            if trace {
                log::info!(target: "tracedraw::edge_trace",
                    "stationary skip id={id:?} reason=cpu_camera size={:?} viewport={:?} zoom={}/{} draft={} paper={}",
                    seed.size, rect.size(), seed.zoom, key.zoom, seed.draft, !seed.quality.transparent_base);
            }
            return None;
        };
        let now = Instant::now();
        if !idle.as_ref().is_some_and(|m| m.target == id && m.key == *seed
            && m.viewport == rect && m.camera == opts.view)
        {
            *idle = Some(IdleMove {
                target: id, key: seed.clone(), viewport: rect, camera: opts.view, since: now,
            });
            *slot = None;
        }
        if slot.is_some() { return None; }
        if let Some(ctx) = background {
            if let Some(delay) = remaining_dwell(idle.as_ref()?.since, now) {
                ctx.request_repaint_after(delay);
                return None;
            }
        }
        let paper = opts.paper;
        let prepared = raster.progressive_page.as_ref().filter(|p| p.matches(doc, page))
            .map(Arc::downgrade);
        let doc = Arc::downgrade(doc);
        let slot = slot.insert(Arc::new(PendingStationary::default()));
        let ready = slot.ready.clone();
        let cancel = slot.cancel.clone();
        Some(move || {
            let Some(doc) = doc.upgrade() else { return };
            let prepared = prepared.and_then(|p| p.upgrade());
            let result = tracedraw_render::StationaryUnderlay::prepare(
                &doc, page, &opts, id, &cancel, prepared.as_deref(),
            );
            drop(prepared);
            drop(doc);
            let published = result.is_some_and(|pixels| ready.set(Arc::new(pixels)).is_ok());
            if super::edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace",
                    "underlay stationary prepared={published} id={id:?} paper={paper} size={}x{} view={:?}",
                    opts.width, opts.height, opts.view);
            }
        })
    }
}

impl Direct {
    fn matches_window(&self, source: &Arc<Document>) -> bool {
        self.canvas.bitmap_window().map_or_else(
            || self.transferred_window.ptr_eq(&Arc::downgrade(source)),
            |window| Arc::ptr_eq(window, source),
        )
    }

    fn adjacent_scene(&self, next: Source) -> bool {
        self.source.revision.checked_add(1) == Some(next.revision)
            && (Source { revision: next.revision, ..self.source }) == next
    }

    fn move_picture(&self, view: &View, rect: Rect, ppp: f32) -> Option<&Frame> {
        let (old, area, scale, frame) = self.last.as_ref()?;
        (old.zoom == view.zoom && old.origin == view.origin && rect == *area && *scale == ppp)
            .then_some(frame)
    }

    fn new(source: Source) -> Self {
        Self {
            source,
            last: None,
            bridge: None,
            move_to: None,
            canvas: Default::default(),
            labels: Default::default(),
            background: Layers::default(),
            carry: None,
            undo_pixels: Default::default(),
            idle_move: None,
            stationary: None,
            detail: None,
            transferred_window: Default::default(),
            resident_zoom: None,
            shown_zoom: None,
            settled: None,
            lower: None,
            startup: Some(Instant::now()),
            waiting_for_underlay: false,
            base_ready: None,
            cpu_only: false,
        }
    }

    // Only reserve a cold canvas. Existing pictures, edits and CPU jobs
    // keep their normal fallback. A stuck adapter must not block the page.
    fn reserve_startup(&self, owner: &Raster, now: Instant) -> bool {
        // The deadline guards scene/device setup only. Once CPU work has
        // started, even a very slow underlay owns the turn until it finishes.
        self.startup.is_some_and(|start| {
            if let Some(base) = self.base_ready {
                // A completed background is visible. Only a stalled top
                // layer can now force the full CPU fallback.
                now.duration_since(base) < Duration::from_secs(15)
            } else {
                self.waiting_for_underlay || now.duration_since(start) < Duration::from_secs(15)
            }
        }) && owner.texture.is_none()
            && owner.job.is_none()
            && owner.key.is_none()
    }

    // Only a front actually shown at native resolution may stand in for
    // a pending discrete zoom. Never hold a pan or a resized viewport.
    fn held(&self, view: &View, screen: Rect, ppp: f32, actual: ViewTransform) -> Option<View> {
        let (old, rect, scale) = self.settled?;
        let prior = camera(&old, screen, ppp);
        (old.zoom < view.zoom && screen == rect && ppp == scale
            && actual.zoom == prior.zoom && actual.origin_x == prior.origin_x
            && actual.origin_y == prior.origin_y).then_some(old)
    }

    // Keep placement metadata only. The CPU cache owns the pixels and may
    // evict or recycle a texture between any two calls.
    fn saved_lower(raster: &Raster, saved: Option<&(super::Key, Piece)>) -> Option<Piece> {
        let (key, piece) = saved?;
        let current = raster.key.as_ref() == Some(key)
            && raster.texture.as_ref().is_some_and(|t| t.id() == piece.id)
            && raster.composite_pan.is_none() && raster.pan_fragments.is_empty();
        let parked = raster.levels.iter().any(|l| l.texture.id() == piece.id && l.key == *key
            && l.pieces.is_empty() && l.display_pieces.is_empty());
        ((current || parked) && !raster.pan_texture.matches(piece.id)).then_some(*piece)
    }

    #[allow(clippy::too_many_arguments)]
    fn frame(
        &mut self,
        ctx: &Context,
        doc: &Arc<Document>,
        view: &View,
        rect: Rect,
        owner: &Raster,
        cold: bool,
        hold: bool,
    ) -> Option<(Frame, Option<f32>)> {
        let ppp = ctx.pixels_per_point();
        let screen = whole_device_pixels(rect, ppp);
        let size = screen.size() * ppp;
        let (width, height) = (size.x.round() as u32, size.y.round() as u32);
        let limit = ctx.input(|i| i.max_texture_side).min(u16::MAX as usize);
        let target = owner.zoom_target.as_ref().unwrap_or(view);
        if width == 0
            || height == 0
            || width.max(height) as usize > limit
            || !target.zoom.is_finite()
            || target.zoom <= 0.
            || !target.origin.is_finite()
            || !view.zoom.is_finite()
            || view.zoom <= 0.
            || !view.origin.is_finite()
        {
            return None;
        }
        let Source {
            page,
            revision,
            complex_effects,
            ..
        } = self.source;
        let gpu = self.canvas.texture(
            ctx,
            doc,
            page,
            revision,
            width,
            height,
            camera(target, screen, ppp),
            self.labels.clone(),
            self.bridge.as_ref().and_then(|old| old.canvas.bitmap_window()).cloned(),
        );
        if gpu.is_none() {
            if !cold || !self.canvas.awaiting_first() {
                return None;
            }
            // An early base can already rasterize and become visible before
            // the worker finishes converting text and indexing the suffix.
            ctx.request_repaint_after(Duration::from_millis(80));
        }
        // Submit to both workers at the requested camera, but compose all
        // layers at the same previous camera until the new front arrives.
        let requested = view;
        let held = gpu.as_ref().and_then(|(_, actual)| {
            if self.canvas.front_size() != Some((width, height)) {
                return None;
            }
            let desired = camera(requested, screen, ppp);
            if actual.zoom == desired.zoom && actual.origin_x == desired.origin_x
                && actual.origin_y == desired.origin_y
            {
                self.settled = Some((*requested, screen, ppp));
                return None;
            }
            if hold && owner.strict_sharp && owner.zoom_target.is_none() {
                return self.held(requested, screen, ppp, *actual);
            }
            None
        });
        // An independent raster must receive the real camera even while
        // the GPU is displaying an older frame. Decide on reuse after its
        // poll, once we know which texture IDs still belong to that view.
        let has_lower = self.canvas.underlay().is_some();
        if !has_lower && gpu.is_some() {
            self.carry = None;
        }
        let view = if has_lower { requested } else { held.as_ref().unwrap_or(requested) };
        let mut background = Vec::new();
        // Start the isolated bitmap before the expensive transparent marks
        // claim the CPU worker. The old mip fills only uncovered pixels.
        let pending = self.canvas.pending_window(camera(view, screen, ppp).zoom);
        let bitmap = self.canvas.bitmap().filter(|_| pending.is_none());
        if let Some((id, bounds)) = bitmap {
            let at = bitmap_rect(view, screen, ppp, bounds);
            if !at.is_finite() || !at.is_positive() {
                return None;
            }
            background.push(Piece {
                id,
                at,
                uv: Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.)),
                clip: rect,
            });
        }
        let window = self.canvas.bitmap_window().or(pending);
        let overview = if pending.is_some() { self.canvas.bitmap() } else { self.canvas.overview() };
        let split = window.is_some();
        let mut waiting_for_detail = false;
        let mut bitmap_pending = false;
        let mut marks_pending = false;
        let native_front = gpu.and_then(|(id, actual)| {
            let desired = camera(view, screen, ppp);
            (cold
                && (owner.opening_preview.is_some() || self.bridge.is_some())
                && self.canvas.front_size() == Some((width, height))
                && actual.zoom == desired.zoom
                && actual.origin_x == desired.origin_x
                && actual.origin_y == desired.origin_y)
                .then_some(id)
        });
        let opening_bitmap = if cold && owner.opening_preview.is_some() && bitmap.is_some() && !split {
            background.first().map(|piece| piece.at.intersect(piece.clip)).filter(|at| at.is_positive())
        } else {
            None
        };
        let early_bands = |layer: &Raster, pieces: &mut Vec<Piece>, behind: bool| {
            if native_front.is_none() && opening_bitmap.is_none() {
                return None;
            }
            let (id, at, bands) = layer.incoming(view, ppp)?;
            let ready = opening_band_clips(rect, native_front.is_some(), opening_bitmap, bands);
            if ready.is_empty() {
                return None;
            }
            let piece = Piece {
                id,
                at,
                clip: rect,
                uv: Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.)),
            };
            if behind {
                pieces.insert(0, piece);
            } else {
                pieces.push(piece);
            }
            Some((native_front, ready))
        };
        if let (Some((id, _)), Some((_, front))) = (bitmap, gpu) {
            self.resident_zoom = Some((id, front.zoom));
        }
        let returning = window.and_then(|_| {
            let (_, front) = gpu?;
            let (id, bounds) = overview?;
            let desired = camera(view, screen, ppp);
            if !returning_mip(self.resident_zoom, id, desired.zoom, front.zoom) {
                return None;
            }
            let at = bitmap_rect(view, screen, ppp, bounds);
            (at.is_finite() && at.is_positive()).then_some(Piece {
                id,
                at,
                clip: rect,
                uv: Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.)),
            })
        });
        if let Some(piece) = returning {
            fill_gaps(&mut background, piece);
        }
        if let Some(source) = window.filter(|_| returning.is_none()) {
            if self.detail.is_none() {
                self.detail = self.bridge.as_deref().and_then(|old| {
                    if !old.matches_window(source) { return None; }
                    let previous = old.detail.as_deref()?;
                    let texture = previous.texture.as_ref()?;
                    let mut key = previous.key.clone()?;
                    if key.page != page || key.revision != old.source.revision
                        || key.preview.is_some() || key.focus.is_some() || key.draft
                        || previous.picture_failed || previous.job.is_some()
                        || previous.composite_pan.is_some() || !previous.pan_fragments.is_empty()
                        || previous.pan_texture.matches(texture.id())
                        || texture.size() != [key.size.0 as usize, key.size.1 as usize]
                    {
                        return None;
                    }
                    key.revision = revision;
                    if super::edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace",
                            "underlay retained bitmap window revision={revision}");
                    }
                    // Keep the old bridge intact. The new raster still checks
                    // camera and display quality before accepting this front.
                    Some(Box::new(Raster {
                        texture: Some(texture.clone()), key: Some(key),
                        page_rect: Some(previous.page_rect?), picture_page: Some(page),
                        shown_fine: previous.shown_fine, ..Default::default()
                    }))
                });
            }
            let detail = self.detail.get_or_insert_with(Box::default);
            detail.main_viewport = Some(rect);
            detail.extreme_underlay = true;
            detail.underlay_overview = true;
            detail.bitmap_detail = true;
            detail.snapshot = Some(Arc::clone(source));
            detail.pan_reuse = owner.pan_reuse;
            detail.margin = owner.margin.min((limit as u32 - width.max(height)) / 2);
            detail.light_zoom = owner.light_zoom;
            detail.zoom_target = owner.zoom_target;
            let picture = detail.texture(ctx, source, page, view, rect, None, revision,
                false, false, complex_effects, false, None, None);
            detail.snapshot = None;
            bitmap_pending = picture.is_none_or(|(id, _)| pending_plane(detail, id, view, ppp));
            // An overview is not a native detail tile. Never composite it
            // under a translucent incoming tile during the opening handoff.
            let opening_detail = cold && owner.opening_preview.is_some() && picture.is_none();
            waiting_for_detail = opening_detail;
            if detail.picture_failed {
                return None;
            }
            if let Some((tex, at)) = picture {
                let at = detail.align_pan_picture(tex, at, view, ppp);
                let ready = native_coverage(detail, &mut background, view, ppp, rect, tex);
                let covered = detail.paint_other_pieces(tex, view, ppp, rect, &ready, |id, at, clip| {
                    background.push(Piece { id, at, clip, uv: detail.picture_uv(id) });
                });
                for clip in crate::canvas::outside(rect, &covered) {
                    background.push(Piece { id: tex, at, clip, uv: detail.picture_uv(tex) });
                }
            }
            if picture.is_none() && !opening_detail {
                native_strips(detail, &mut background, view, ppp, rect);
            }
            // Native detail from a previous pan takes precedence over the
            // overview. Only uncovered rectangles can receive another layer.
            fill_cached_marks(&mut background, 0, detail, view, ppp, rect);
            if let Some((id, bounds)) = overview.filter(|_| !opening_detail) {
                let at = bitmap_rect(view, screen, ppp, bounds);
                if at.is_finite() && at.is_positive() {
                    fill_gaps(&mut background, Piece {
                        id, at, clip: rect,
                        uv: Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.)),
                    });
                }
            }
            // BitmapBase requires an untransformed full-page bitmap. Keep the
            // normal canvas fallback eligible if the detail worker has no
            // overview and its native or parked strips still leave a gap.
            // Returning a marks-only frame here would disable both fallbacks.
            if !opening_detail && overview.is_none() {
                let visible = bitmap_rect(view, screen, ppp, source.page(page).ok()?.rect()).intersect(rect);
                if !bitmap_covered(&background, visible) {
                    if super::edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace",
                            "extreme incomplete bitmap ms={} zoom={} pieces={}",
                            super::edge_trace_ms(), view.zoom, background.len());
                    }
                    ctx.request_repaint_after(Duration::from_millis(32));
                    return None;
                }
            }
        } else if let Some(detail) = &mut self.detail {
            if detail.job.is_some() {
                detail.cancel_pending();
            }
        }
        if let Some(base) = self.canvas.underlay() {
            // Keep the lower layers' worker, pan cache and snapshot separate
            // from the full CPU fallback, even when the revision is identical.
            #[cfg(not(test))]
            let retain = super::retained_texture_budget(ctx) >= super::RetentionBudget::Separate;
            #[cfg(test)]
            let retain = true;
            let raster = self.background.select(base, retain, |old| {
                // Keep one complete front texture and its immutable geometry.
                // Never park a partial pan or a still-running zoom.
                let geometry = old.progressive_page.take();
                if old.picture_failed
                    || old.job.is_some()
                    || old.composite_pan.is_some()
                    || !old.pan_fragments.is_empty()
                    || old.key.is_none()
                    || old.texture.as_ref().is_none_or(|t| {
                        let [w, h] = t.size();
                        w.saturating_mul(h) > 8 * 1024 * 1024
                    })
                {
                    // A zoom may interrupt painting after the contour paths
                    // are ready. Retain the page, never its incomplete pixels.
                    let Some(page) = geometry else { return false };
                    *old = Raster::default();
                    old.progressive_page = Some(page);
                    return true;
                }
                old.cancel_pending();
                old.progressive_page = geometry;
                old.pan_ahead = None;
                old.levels.clear();
                true
            });
            if let Some(seed) = self.carry.take() {
                raster.underlay_seed = Some(seed);
            }
            raster.main_viewport = Some(rect);
            raster.transparent_base = bitmap.is_some() || split;
            raster.extreme_underlay = true;
            raster.underlay_overview = bitmap.is_some() || overview.is_some();
            raster.snapshot = Some(Arc::clone(base));
            raster.pan_reuse = owner.pan_reuse;
            raster.margin = owner.margin.min((limit as u32 - width.max(height)) / 2);
            raster.light_zoom = owner.light_zoom;
            raster.zoom_target = owner.zoom_target;
            let picture = raster.texture(
                ctx,
                base,
                page,
                view,
                rect,
                None,
                revision,
                false,
                false,
                complex_effects,
                false,
                None,
                None,
            );
            raster.snapshot = None;
            // A drag takes over an existing preparation. Discard speculative
            // work when the selection or camera changes before a commit.
            if owner.move_hint.is_none() && self.idle_move.as_ref().is_some_and(|m| {
                owner.stationary_target != Some(m.target) || owner.zoom_target.is_some()
                    || raster.key.as_ref() != Some(&m.key) || !retain
            }) {
                self.stationary = None;
                self.idle_move = None;
            }
            if let Some(id) = owner.stationary_target.filter(|_| {
                retain && !cold && !hold && !self.cpu_only && owner.zoom_target.is_none()
                    && owner.move_hint.is_none() && picture.is_some() && raster.job.is_none()
                    && raster.pan_fragments.is_empty() && raster.composite_pan.is_none()
                    && self.undo_pixels.get().is_none()
            }) {
                if let Some(key) = raster.key.as_ref().filter(|k| k.page == page
                    && k.revision == revision && k.zoom == view.zoom && k.ppp == ppp)
                {
                    if let Some(task) = Self::prepare_stationary(
                        &mut self.stationary, &mut self.idle_move, raster, base, key, id, Some(ctx),
                    ) {
                        if super::start_worker("canvas-idle-move", task).is_err() {
                            self.stationary = None;
                        }
                    }
                }
            }
            // A separate raster owns the lower layers. Starting a full
            // document render here would compete for the same worker turn
            // and paint the entire map twice. Wait for a worker turn even
            // when another page briefly occupies the CPU worker pool.
            if cold
                && picture.is_none()
                && !raster.picture_failed
                && (raster.job.is_some() || self.canvas.awaiting_first())
            {
                if !self.waiting_for_underlay && super::edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace",
                        "extreme underlay pending ms={} revision={revision} zoom={:.4} bitmap={}",
                        super::edge_trace_ms(), view.zoom, bitmap.is_some());
                }
                self.waiting_for_underlay = raster.job.is_some();
                ctx.request_repaint_after(Duration::from_millis(250));
                // No partial canvas is a completed revision. Keep a loading
                // indication even if the GPU layer happens to finish first.
                let early = if waiting_for_detail {
                    None
                } else {
                    early_bands(raster, &mut background, false)
                };
                return Some((
                    Frame {
                        background,
                        top: None, early,
                        enlarged: None,
                        at: screen,
                    },
                    None,
                ));
            }
            // A new lower layer may be queued behind the bitmap. Keep
            // presenting the registered background and GPU front instead
            // of starting a second full-document CPU render.
            if picture.is_none() && !raster.picture_failed && !background.is_empty()
                && (raster.job.is_some() || raster.failed_key.is_none())
            {
                if let Some((top, actual)) = gpu {
                    let size = self.canvas.front_size().unwrap_or((width, height));
                    let at = project_front(view, screen, ppp, actual, size);
                    let native = size == (width, height) && actual == camera(view, screen, ppp);
                    let lower = background.len();
                    if native {
                        pending_marks(raster, &mut background, page, revision, view, ppp, rect);
                    } else if bitmap.is_some() && raster.requested_picture.as_ref()
                        .is_some_and(|k| k.page == page && k.revision == revision)
                    {
                        fill_cached_marks(&mut background, lower, raster, view, ppp, rect);
                    }
                    if super::edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace",
                            "extreme pending composition ms={} revision={revision} native={native} split={split} lower={lower} marks={}",
                            super::edge_trace_ms(), background.len() - lower);
                    }
                    ctx.request_repaint_after(Duration::from_millis(32));
                    return Some((Frame { background, top: Some(top), early: None, enlarged: None, at }, None));
                }
            }
            let (tex, at) = picture?;
            if raster.picture_failed || raster.shown_revision() != Some(revision) {
                return None;
            }
            if let (Some(old), Some((top, _))) = (held.filter(|_| !split), gpu) {
                if let Some(piece) = Self::saved_lower(raster, self.lower.as_ref()) {
                    if let (Some((_, bounds)), Some(layer)) = (bitmap, background.first_mut()) {
                        layer.at = bitmap_rect(&old, screen, ppp, bounds);
                    }
                    background.push(piece);
                    return Some((Frame {
                        background, top: Some(top), early: None, enlarged: None, at: screen,
                    }, Some(old.zoom)));
                }
            }
            self.lower = None;
            // Only marks occlude cached marks. The bitmap plane must remain
            // underneath even when the transparent plane is incomplete.
            marks_pending = pending_plane(raster, tex, view, ppp);
            let marks_start = background.len();
            let at = raster.align_pan_picture(tex, at, view, ppp);
            // A reused pan can have multiple textures. Paint each pixel only
            // once, otherwise translucent edges darken at strip boundaries.
            let ready = native_coverage(raster, &mut background, view, ppp, rect, tex);
            let covered = raster.paint_other_pieces(tex, view, ppp, rect, &ready, |id, at, clip| {
                background.push(Piece {
                    id,
                    at,
                    clip,
                    uv: raster.picture_uv(id),
                });
            });
            let uv = raster.picture_uv(tex);
            if covered.is_empty() {
                let piece = Piece { id: tex, at, clip: rect, uv };
                if hold && owner.strict_sharp && raster.job.is_none()
                    && raster.texture.as_ref().is_some_and(|t| t.id() == tex)
                    && !raster.pan_texture.matches(tex)
                    && gpu.is_some_and(|(_, actual)| actual == camera(view, screen, ppp))
                {
                    if let Some(key) = raster.key.as_ref().filter(|k| k.zoom == view.zoom && k.ppp == ppp) {
                        self.lower = Some((key.clone(), piece));
                    }
                }
                background.push(piece);
            } else {
                for clip in crate::canvas::outside(rect, &covered) {
                    background.push(Piece {
                        id: tex,
                        at,
                        clip,
                        uv,
                    });
                }
            }
            // A separate bitmap cannot cover holes in the transparent marks.
            fill_cached_marks(&mut background, marks_start, raster, view, ppp, rect);
            if bitmap.is_none() {
                if let Some((id, bounds)) = self.canvas.overview().filter(|_| !split) {
                    let at = bitmap_rect(view, screen, ppp, bounds);
                    if at.is_finite() && at.is_positive() {
                        fill_gaps(&mut background, Piece {
                            id, at, clip: rect,
                            uv: Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.)),
                        });
                    }
                }
            }
        } else {
            self.lower = None;
            self.background = Layers::default();
        }
        if waiting_for_detail && owner.opening_preview.is_some() && cold {
            ctx.request_repaint_after(Duration::from_millis(32));
            let early = self.detail.as_deref().and_then(|detail| early_bands(detail, &mut background, true));
            return Some((Frame {background, top: None, early, enlarged: None, at: screen}, None));
        }
        let Some((top, actual)) = gpu else {
            if self.canvas.underlay().is_some() && self.base_ready.is_none() {
                self.base_ready = Some(Instant::now());
                if super::edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace",
                        "extreme early base visible ms={} revision={revision} zoom={:.4}",
                        super::edge_trace_ms(), view.zoom);
                }
            }
            return Some((
                Frame {
                    background,
                    top: None,
                    early: opening_bitmap.filter(|_| has_lower).map(|at| (None, vec![at])),
                    enlarged: None,
                    at: screen,
                },
                None,
            ));
        };
        // Keep the previous frame at its native pixel size while the
        // worker reallocates the two targets for a resized window.
        let (w, h) = self.canvas.front_size().unwrap_or((width, height));
        let at = project_front(view, screen, ppp, actual, (w, h));
        // The split bitmap and transparent marks complete independently.
        // Show the native front immediately, with marks above the overview,
        // but do not park this mixed resolution frame for a later zoom.
        if !cold && split && (bitmap_pending || marks_pending)
            && (w, h) == (width, height) && actual == camera(view, screen, ppp)
            && !background.is_empty()
        {
            if super::edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace",
                    "extreme native handoff ms={} revision={revision} bitmap_pending={bitmap_pending} marks_pending={marks_pending} pieces={}",
                    super::edge_trace_ms(), background.len());
            }
            ctx.request_repaint_after(Duration::from_millis(16));
            return Some((Frame { background, top: Some(top), early: None, enlarged: None, at }, None));
        }
        let enlarged = if camera(view, screen, ppp).zoom > actual.zoom
            && at.is_finite() && at.is_positive()
        {
            self.canvas.enlarged_front(top, at, ppp)
        } else {
            None
        };
        Some((
            Frame {
                background,
                top: Some(top), early: None,
                enlarged,
                at,
            },
            Some(actual.zoom as f32 / ppp),
        ))
    }
}

// The UI already validated a local edit against the previous CPU picture.
// Give its patch priority over starting another full spatial index.
fn pending_move_handoff(
    revision: u64,
    displayed: Option<u64>,
    damage: Option<u64>,
    commit: Option<u64>,
    running: Option<u64>,
) -> bool {
    displayed.and_then(|old| old.checked_add(1)) == Some(revision)
        && (damage == Some(revision)
            || (commit == Some(revision) && running == Some(revision)))
}

#[test]
fn local_edit_yields_only_until_the_correct_cpu_picture_arrives() {
    let old = Some(5);
    let new = Some(6);
    assert!(pending_move_handoff(6, old, new, new, None));
    assert!(pending_move_handoff(6, old, None, new, new));
    assert!(!pending_move_handoff(6, new, None, new, new));
    assert!(!pending_move_handoff(6, old, None, new, None));
    assert!(!pending_move_handoff(6, old, old, old, old));
    assert!(!pending_move_handoff(6, None, new, new, None));
}

impl Raster {
    pub(crate) fn has_move_bridge(&self, revision: u64) -> bool {
        self.extreme.as_ref().is_some_and(|d| {
            d.move_to == Some(revision) || (d.source.revision == revision && d.bridge.is_some())
        })
    }

    pub(super) fn exact_drag_source(&self, page: PageId, revision: u64, view: &View, ppp: f32) -> bool {
        self.extreme.as_ref().is_some_and(|scene| {
            scene.source.page == page && scene.source.revision == revision
                && self.main_viewport.is_some_and(|rect| scene.move_picture(view, rect, ppp).is_some())
        })
    }

    pub(crate) fn paint_move_fallback(
        &self, painter: &Painter, instance: u64, page: PageId, revision: u64, view: &View, rect: Rect,
    ) -> bool {
        let Some(active) = self.extreme.as_ref() else { return false };
        if active.source.page != page || active.source.instance != instance
            || (active.source.revision != revision
                && active.move_to != Some(revision)
                && self.move_commit != Some((active.source.revision, revision)))
        {
            return false;
        }
        let old = active.bridge.as_deref().unwrap_or(active);
        let Some(frame) = old.move_picture(view, rect, painter.ctx().pixels_per_point()) else {
            return false;
        };
        frame.clone().paint(painter, rect, None)
    }

    // A bridge can display the previous top texture while the new scene
    // is pending. Only the renderer knows which revision it has presented.
    pub(crate) fn waiting_for_direct_revision(&self, revision: u64) -> bool {
        self.direct_revision() != Some(revision)
    }

    pub(super) fn direct_revision(&self) -> Option<u64> {
        let direct = self.extreme.as_ref()?;
        direct.shown_zoom.map(|_| direct.source.revision)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn extreme_texture(
        &mut self,
        ctx: &Context,
        instance: u64,
        page: PageId,
        revision: u64,
        view: &View,
        rect: Rect,
        complex_effects: bool,
        eligible: bool,
        change: Option<tracedraw_core::MoveChange>,
        hold: bool,
        dragging: bool,
    ) -> Option<Frame> {
        let source = Source {
            sampling: (
                tracedraw_render::smooth_bitmaps(),
                tracedraw_render::sharpen_reduced(),
            ),
            instance,
            page,
            revision,
            complex_effects,
        };
        let mut prior = self.extreme.take();
        // Layout is independent of the camera. A simultaneous pan can
        // disqualify the previous picture without changing any glyphs.
        let labels = prior.as_ref().filter(|old| {
            old.source.instance == instance && old.source.page == page
                && old.source.revision != revision
                && (self.move_commit == Some((old.source.revision, revision))
                    || old.move_to == Some(revision))
        }).map(|old| old.labels.clone());
        let ppp = ctx.pixels_per_point();
        let carry = if eligible && self.zoom_target.is_none()
            && prior.as_ref().is_some_and(|old| self.move_commit == Some((old.source.revision, revision))
                || old.move_to == Some(revision))
        {
            let spare = super::allow_spare_scene(ctx);
            prior.as_mut().and_then(|old| {
                // A visible bridge already owns this snapshot. Allow one
                // small return image even without budget for an extra scene.
                if !spare && old.move_picture(view, rect, ppp).is_none() { return None; }
                let seed = UnderlaySeed::take(old, source)?;
                (spare || seed.pixels.pixels.len() <= 1024 * 1024).then_some(seed)
            })
        } else {
            None
        };
        let mut bridge = None;
        if eligible && prior.as_ref().is_some_and(|old| {
            (self.move_commit == Some((old.source.revision, revision)) || old.move_to == Some(revision))
                && old.source.revision != revision
                && Source { revision, ..old.source } == source
                && old.move_picture(view, rect, ppp).is_some()
        }) {
            bridge = prior.take();
            if let Some(old) = &mut bridge {
                old.move_to = Some(revision);
                old.shown_zoom = None;
            }
        }
        // A different camera disqualifies pixels but not the upper scene.
        let mut donor = if eligible && change.is_some_and(|c| c.revision == revision)
            && prior.as_ref().is_some_and(|old| old.adjacent_scene(source))
        {
            prior.take()
        } else {
            None
        };
        let previous = prior.filter(|d| d.source == source);
        if !eligible
            || self.live_region.is_some()
            || self.defer
            || self.follows_zoom
            || !extreme_gpu::enabled()
        {
            // A transient editing overlay hides the picture. A changed
            // source, cancellation or memory pressure still drops the worker.
            if bridge.is_some() && extreme_gpu::enabled() {
                self.extreme = bridge;
            } else if dragging && extreme_gpu::enabled() {
                self.extreme = previous.filter(|d| d.last.is_some() || d.bridge.is_some());
                if let Some(d) = &mut self.extreme {
                    d.shown_zoom = None;
                }
            } else if !eligible && !self.defer && !self.follows_zoom && self.live_region.is_none()
                && extreme_gpu::enabled() && super::allow_spare_scene(ctx)
            {
                self.extreme = previous.filter(|d| d.startup.is_none() && !d.cpu_only);
                if let Some(d) = &mut self.extreme {
                    d.shown_zoom = None;
                    d.settled = None;
                    d.lower = None;
                }
            }
            return None;
        }
        if previous.is_none()
            && self.zoom_target.is_none()
            && pending_move_handoff(
                revision,
                self.key.as_ref().filter(|key| key.page == page).map(|key| key.revision),
                self.move_damage.as_ref().map(|(rev, _)| *rev),
                self.move_commit_revision,
                self.job.as_ref().filter(|job| job.key.page == page).map(|job| job.key.revision),
            )
        {
            self.extreme = bridge.or(donor);
            return None;
        }
        let Some(doc) = self.snapshot.as_ref() else {
            self.extreme = previous.or(bridge).or(donor);
            return None;
        };
        let mut direct = previous
            .unwrap_or_else(|| {
                let mut direct = Box::new(Direct::new(source));
                if let Some(seed) = &carry {
                    direct.undo_pixels = seed.outgoing.clone();
                }
                direct.carry = carry;
                if let Some(labels) = labels {
                    direct.labels = labels;
                }
                // Only the engine can certify a single compact edit. The
                // scene donor never presents its old pixels.
                let visible_bridge = bridge.is_some();
                if let (Some(old), Some(change)) = (bridge.as_mut().or(donor.as_mut()), change) {
                    if old.adjacent_scene(source)
                        && change.revision == revision
                        && old.canvas.can_transfer()
                    {
                        // The bridge, seed and renderer must describe the same
                        // snapshot. Drop the extra strong reference before the
                        // worker tries to reuse its unique layer allocation.
                        let proof = direct.carry.as_mut().and_then(|seed| {
                            if !Arc::ptr_eq(&seed.doc, old.canvas.underlay()?) || seed.key.wireframe {
                                return None;
                            }
                            let (layer, damage) = tracedraw_render::compact_move_bounds(&seed.doc, doc, page, change)?;
                            let source = Arc::downgrade(&seed.doc);
                            seed.doc = doc.clone();
                            Some((source, Translation {
                                location: (layer, change.index, change.target),
                                from: change.before, to: change.after, damage,
                            }))
                        });
                        let reused = old.canvas.reuse_upper(doc, change, page);
                        if let Some(proof) = proof {
                            if let (Some(seed), Some(next)) = (&mut direct.carry, old.canvas.underlay().filter(|_| !old.canvas.failed())) {
                                seed.doc = next.clone();
                                if reused { seed.certified = Some(proof); }
                            } else {
                                direct.carry = None;
                            }
                        }
                        if reused {
                            if let Some(window) = old.canvas.bitmap_window() {
                                old.transferred_window = Arc::downgrade(window);
                            }
                            direct.canvas = std::mem::take(&mut old.canvas);
                        } else if let Some(bounds) = tracedraw_render::extreme_scene::MapScene::upper_damage(
                            doc, page, change,
                        ) {
                            if visible_bridge && self.zoom_target.is_none() {
                                direct.canvas.inherit_region(&mut old.canvas, bounds);
                            }
                        }
                    }
                }
                direct.bridge = bridge;
                direct
            });
        if self.key.as_ref().is_some_and(|key| key.page == page && key.revision == revision
            && key.preview.is_none() && self.texture.is_some() && !self.picture_failed)
        {
            direct.bridge = None;
        }
        if direct.cpu_only {
            self.extreme = Some(direct);
            return None;
        }
        let cold = direct.reserve_startup(self, Instant::now());
        direct.last = None;
        let mut frame = direct.frame(ctx, doc, view, rect, self, cold, hold);
        if let Some((image, Some(zoom))) = frame.as_ref() {
            direct.bridge = None;
            if *zoom == view.zoom && image.top.is_some() && image.enlarged.is_none()
                && direct.settled.is_some_and(|(v, screen, scale)| {
                    v.zoom == view.zoom && v.origin == view.origin
                        && screen == whole_device_pixels(rect, ppp) && scale == ppp
                })
            {
                direct.last = Some((*view, rect, ppp, image.clone()));
            }
        } else if self.opening_preview.is_none()
            && frame.as_ref().is_some_and(|(f, _)| f.top.is_none())
        {
            // While the replacement scene is cold the old picture is just a
            // backdrop. It must never acknowledge the new document revision.
            if let Some(old) = direct.bridge.as_deref().and_then(|d| d.move_picture(view, rect, ppp)) {
                if let Some((pending, _)) = frame.as_mut() {
                    pending.reveal_move_bands(old, rect);
                }
                ctx.request_repaint_after(Duration::from_millis(32));
            }
        }
        let zoom = frame.as_ref().and_then(|(_, zoom)| *zoom);
        if frame.is_none() || zoom.is_some() {
            if let Some(start) = direct.startup.take() {
                if frame.is_none()
                    && (direct.canvas.failed()
                        || (direct.canvas.awaiting_first()
                            && self.texture.is_none()
                            && self.job.is_none()))
                {
                    // Once a cold start falls back, late GPU results must
                    // not start a second CPU render of the same document.
                    direct.cpu_only = true;
                    direct.canvas = extreme_gpu::Canvas::default();
                    direct.background = Layers::default();
                    direct.carry = None;
                }
                if super::edge_trace_enabled() {
                    let result = if frame.is_none() { "fallback" } else { "ready" };
                    log::info!(target: "tracedraw::edge_trace",
                        "extreme startup {result} ms={} revision={revision} elapsed_ms={} underlay={}",
                        super::edge_trace_ms(), start.elapsed().as_millis(), direct.waiting_for_underlay);
                }
            }
            direct.waiting_for_underlay = false;
        }
        if zoom.is_some() {
            if direct.shown_zoom.is_none() {
                // Discard the complete CPU image once both layers are ready.
                // Never let it return as a placeholder after leaving GPU mode.
                self.texture = None;
                self.option_pan_pixels = None;
                self.invalidate();
                self.page_rect = None;
                self.picture_page = Some(page);
                self.awaiting_page = false;
                self.picture_failed = false;
            }
            if direct.shown_zoom != zoom {
                self.renders += 1;
            }
            self.zoom_target = None;
        }
        direct.shown_zoom = zoom;
        // A pending request has no texture yet. Keep its worker alive.
        self.extreme = Some(direct);
        frame.map(|(frame, _)| frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_camera_is_reprojected_at_device_scale() {
        let rect = Rect::from_min_size(pos2(10., 20.), vec2(400., 300.));
        let mut view = View {
            origin: pos2(40., 80.),
            zoom: 4.,
        };
        let actual = camera(&view, rect, 2.);
        assert_eq!(project(&view, rect, 2., actual), rect);
        let larger = Rect::from_min_size(rect.min, vec2(600., 400.));
        assert_eq!(project_front(&view, larger, 2., actual, (800, 600)), rect);
        assert_eq!(project_front(&view, larger, 2., actual, (1200, 800)), larger);
        view.zoom = 8.;
        view.origin += vec2(3., -5.);
        let at = project(&view, rect, 2., actual);
        assert_eq!(at.min + vec2(60., 120.), view.origin);
        assert_eq!(at.size(), rect.size() * 2.);
    }

    #[test]
    fn bitmap_and_vectors_use_one_snapped_camera() {
        let view = View {
            origin: pos2(13.25, 29.75),
            zoom: 2.,
        };
        let screen = Rect::from_min_size(pos2(10., 20.), vec2(100., 50.));
        let r = tracedraw_core::geometry::Rect::new(-1., -3., 9., 5.);
        let at = bitmap_rect(&view, screen, 2., r);
        assert_eq!(at.min, pos2(11.5, 20.));
        assert_eq!(at.max, pos2(31.5, 36.));
    }

    #[test]
    fn resident_bitmap_snaps_both_edges_before_converting_to_points() {
        let screen = Rect::from_min_size(pos2(10., 20.), vec2(100., 50.));
        let mut view = View {
            origin: screen.min,
            zoom: 2.,
        };
        // At 125% DPI the device edges are (-0.75, -1.75) and (8.75, 6.25).
        let bounds = tracedraw_core::geometry::Rect::new(-0.3, -2.5, 3.5, 0.7);
        let at = bitmap_rect(&view, screen, 1.25, bounds);
        assert_eq!(at.min, screen.min + vec2(-1., -2.) / 1.25);
        assert_eq!(at.max, screen.min + vec2(9., 6.) / 1.25);
        view.origin += vec2(4., -4.);
        let moved = bitmap_rect(&view, screen, 1.25, bounds);
        assert_eq!(moved.min, screen.min + vec2(4., -7.) / 1.25);
        assert_eq!(moved.max, screen.min + vec2(14., 1.) / 1.25);
    }

    #[test]
    fn cold_scene_reservation_expires_and_never_replaces_a_cpu_picture() {
        let mut direct = Direct::new(Source {
            sampling: (true, false),
            instance: 1,
            page: PageId(1),
            revision: 2,
            complex_effects: false,
        });
        let start = Instant::now();
        direct.startup = Some(start);
        let mut owner = Raster::default();
        assert!(direct.reserve_startup(&owner, start));
        assert!(!direct.reserve_startup(&owner, start + Duration::from_secs(15)));
        direct.waiting_for_underlay = true;
        assert!(direct.reserve_startup(&owner, start + Duration::from_secs(25)));
        direct.base_ready = Some(start + Duration::from_secs(25));
        assert!(direct.reserve_startup(&owner, start + Duration::from_secs(26)));
        assert!(!direct.reserve_startup(&owner, start + Duration::from_secs(40)));
        direct.base_ready = None;
        owner.texture = Some(Context::default().load_texture(
            "existing",
            egui::ColorImage::filled([1, 1], Color32::WHITE),
            egui::TextureOptions::LINEAR,
        ));
        assert!(!direct.reserve_startup(&owner, start));
        owner.texture = None;
        direct.startup = None;
        assert!(!direct.reserve_startup(&owner, start));
        assert!(!direct.canvas.awaiting_first());
    }

    #[test]
    fn cached_marks_survive_a_queued_bitmap_handoff_but_not_an_edit() {
        let ctx = Context::default();
        let texture = ctx.load_texture("marks", egui::ColorImage::filled([4, 4], Color32::WHITE),
            egui::TextureOptions::LINEAR);
        let key = super::super::Key {
            page: PageId(1), revision: 4, zoom: 1., ppp: 1., size: (4, 4),
            offset: vec2(0., 0.), draft: false,
            quality: super::super::ViewQuality::current(false, false, true),
            preview: None, focus: None, pixels: None, wireframe: false,
            simulate_overprints: false, complex_effects: false, proof: false,
        };
        let view = View { origin: pos2(0., 4.), zoom: 1. };
        let area = tracedraw_core::geometry::Rect::new(0., 0., 4., 4.);
        let rect = view.rect_to_screen(area);
        let mut raster = Raster { requested_picture: Some(key.clone()), ..Default::default() };
        let level = raster.parked_texture(key.clone(), texture.clone(), area);
        raster.levels.push(level);
        let bitmap = Piece { id: TextureId::Managed(999), at: rect, clip: rect, uv: rect };
        let mut pieces = vec![bitmap];
        // The split window has no single bitmap texture. Its two halves
        // must not clip away transparent marks from the same scale.
        let mut left = bitmap;
        left.clip.max.x = 2.;
        let mut right = bitmap;
        right.clip.min.x = 2.;
        let mut split = vec![left, right];
        assert!(native_plane(&raster, texture.id(), &view, 1.));
        assert!(!native_plane(&raster, texture.id(), &view, 2.));
        let zoomed = View { origin: view.origin, zoom: 2. };
        raster.requested_picture = Some(super::super::Key { zoom: 2., ..key.clone() });
        assert!(!native_plane(&raster, texture.id(), &zoomed, 1.));
        raster.waiting_for_turn = true;
        assert!(pending_plane(&raster, texture.id(), &zoomed, 1.));
        raster.waiting_for_turn = false;
        assert!(!pending_plane(&raster, texture.id(), &view, 1.));
        pending_marks(&raster, &mut split, key.page, 4, &zoomed, 1., rect);
        assert_eq!(split.len(), 2, "never magnify cached labels");
        raster.requested_picture = Some(key.clone());
        pending_marks(&raster, &mut split, key.page, 5, &view, 1., rect);
        pending_marks(&raster, &mut split, key.page, 4, &view, 2., rect);
        assert_eq!(split.len(), 2);
        pending_marks(&raster, &mut split, key.page, 4, &view, 1., rect);
        assert_eq!(split.len(), 3);
        assert_eq!((split[2].id, split[2].clip), (texture.id(), rect));
        let stale = TextureId::Managed(998);
        assert!(native_coverage(&raster, &mut pieces, &view, 2., rect, stale).is_empty());
        assert_eq!(native_coverage(&raster, &mut pieces, &view, 1., rect, stale), vec![rect]);
        assert_eq!(pieces[1].id, texture.id());
        pieces.truncate(1);
        fill_cached_marks(&mut pieces, 1, &raster, &view, 1., rect);
        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces[1].id, texture.id());
        fill_cached_marks(&mut pieces, 1, &raster, &view, 1., rect);
        assert_eq!(pieces.len(), 2);
        pieces.truncate(1);
        raster.requested_picture = Some(super::super::Key { revision: 5, ..key });
        assert!(!native_plane(&raster, texture.id(), &view, 1.));
        fill_cached_marks(&mut pieces, 1, &raster, &view, 1., rect);
        assert_eq!(pieces.len(), 1);
    }

    #[test]
    fn native_hold_requires_the_same_live_or_parked_lower_texture() {
        let ctx = Context::default();
        let texture = ctx.load_texture("base", egui::ColorImage::filled([4, 4], Color32::WHITE),
            egui::TextureOptions::LINEAR);
        let key = super::super::Key {
            page: PageId(1), revision: 4, zoom: 1., ppp: 1., size: (4, 4),
            offset: vec2(0., 0.), draft: false,
            quality: super::super::ViewQuality::current(false, false, false),
            preview: None, focus: None, pixels: None, wireframe: false,
            simulate_overprints: false, complex_effects: false, proof: false,
        };
        let piece = Piece { id: texture.id(), at: Rect::EVERYTHING,
            clip: Rect::EVERYTHING, uv: Rect::EVERYTHING };
        let saved = (key.clone(), piece);
        let mut raster = Raster { texture: Some(texture.clone()), key: Some(key.clone()), ..Default::default() };
        assert!(Direct::saved_lower(&raster, Some(&saved)).is_some());
        raster.key = Some(super::super::Key { revision: 5, ..key.clone() });
        assert!(Direct::saved_lower(&raster, Some(&saved)).is_none());
        raster.texture = None;
        let level = raster.parked_texture(key, texture,
            tracedraw_core::geometry::Rect::new(0., 0., 4., 4.));
        raster.levels.push(level);
        assert!(Direct::saved_lower(&raster, Some(&saved)).is_some());
        raster.levels.clear();
        assert!(Direct::saved_lower(&raster, Some(&saved)).is_none());
    }

    #[test]
    fn native_hold_rejects_pan_resize_dpi_and_intermediate_fronts() {
        let mut direct = Direct::new(Source {
            sampling: (true, false), instance: 1, page: PageId(1), revision: 2,
            complex_effects: false,
        });
        let rect = Rect::from_min_size(pos2(3., 4.), vec2(240., 200.));
        let old = View { zoom: 2., origin: pos2(20., 40.) };
        let mut next = old;
        let front = camera(&old, rect, 1.5);
        direct.settled = Some((old, rect, 1.5));
        next.origin.x += 12.;
        assert!(direct.held(&next, rect, 1.5, front).is_none());
        next.zoom *= 2.;
        assert!(direct.held(&next, rect, 1.5, front).is_some());
        assert!(direct.held(&next, rect.expand(1.), 1.5, front).is_none());
        assert!(direct.held(&next, rect, 2., front).is_none());
        assert!(direct.held(&next, rect, 1.5, camera(&next, rect, 1.5)).is_none());
    }

    #[test]
    fn move_bands_replace_both_old_layers_without_double_blending() {
        let at = Rect::from_min_size(pos2(0., 0.), vec2(100., 60.));
        let band = Rect::from_min_size(at.min, vec2(100., 30.));
        let layer = |id| Piece { id: TextureId::User(id), at, uv: at, clip: at };
        let old = Frame {
            background: vec![layer(1)], top: Some(TextureId::User(2)),
            early: None, enlarged: None, at,
        };
        let mut pending = Frame {
            background: vec![layer(3)], top: None, enlarged: None, at,
            early: Some((Some(TextureId::User(4)), vec![band])),
        };
        pending.reveal_move_bands(&old, at);
        let ids = |y| pending.background.iter()
            .filter(|p| p.clip.contains(pos2(50., y)))
            .map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(ids(15.), vec![TextureId::User(3), TextureId::User(4)]);
        assert_eq!(ids(45.), vec![TextureId::User(1), TextureId::User(2)]);
        assert!(pending.top.is_none());
    }

    #[test]
    fn move_backdrop_is_scoped_to_the_original_device_view() {
        let source = Source {
            sampling: (true, false),
            instance: 1, page: PageId(1), revision: 2, complex_effects: false,
        };
        let mut direct = Direct::new(source);
        let view = View { zoom: 3., origin: pos2(5., 10.) };
        let rect = Rect::from_min_size(pos2(1., 2.), vec2(100., 60.));
        let image = Frame {
            background: Vec::new(), top: Some(TextureId::User(7)), early: None,
            enlarged: None, at: rect,
        };
        direct.last = Some((view, rect, 1.25, image));
        assert!(direct.move_picture(&view, rect, 1.25).is_some());
        assert!(direct.move_picture(&view, rect, 1.).is_none());
        assert!(direct.move_picture(&view, rect.expand(1.), 1.25).is_none());
        assert!(direct.move_picture(&View { zoom: 2., ..view }, rect, 1.25).is_none());
        assert!(direct.move_picture(&View { origin: pos2(6., 10.), ..view }, rect, 1.25).is_none());
        assert!(direct.adjacent_scene(Source { revision: 3, ..source }));
        assert!(!direct.adjacent_scene(Source { revision: 4, ..source }));
        assert!(!direct.adjacent_scene(Source { revision: 3, instance: 2, ..source }));
        assert!(!direct.adjacent_scene(Source { revision: 3, page: PageId(2), ..source }));
        let mut next = Direct::new(Source { revision: 3, ..source });
        next.bridge = Some(Box::new(direct));
        let mut raster = Raster { extreme: Some(Box::new(next)), ..Default::default() };
        assert_eq!(raster.direct_revision(), None);
        assert!(raster.waiting_for_direct_revision(3));
        assert!(raster.has_move_bridge(3));
        assert!(!raster.has_move_bridge(4));
        let active = raster.extreme.as_mut().unwrap();
        let old = active.bridge.as_ref().unwrap().move_picture(&view, rect, 1.25).unwrap();
        let mut pending = Frame {
            background: Vec::new(), top: None, early: None, enlarged: None, at: rect,
        };
        pending.reveal_move_bands(old, rect);
        assert!(pending.top.is_some());
        assert!(raster.waiting_for_direct_revision(3));
        raster.extreme.as_mut().unwrap().shown_zoom = Some(view.zoom);
        assert!(!raster.waiting_for_direct_revision(3));
    }

    #[test]
    fn hidden_scene_cannot_report_a_picture_or_cross_revisions() {
        let source = Source {
            sampling: (tracedraw_render::smooth_bitmaps(), tracedraw_render::sharpen_reduced()),
            instance: 1, page: PageId(1), revision: 2, complex_effects: false,
        };
        let mut direct = Direct::new(source);
        direct.startup = None;
        direct.shown_zoom = Some(2.);
        let mut raster = Raster { extreme: Some(Box::new(direct)), ..Default::default() };
        for revision in [2, 3] {
            assert!(raster.extreme_texture(&Context::default(), 1, source.page, revision,
                &View::default(), Rect::NOTHING, false, false, None, false, false).is_none());
            assert!(raster.direct_revision().is_none());
            assert_eq!(raster.extreme.is_some(), revision == 2 && extreme_gpu::enabled());
        }
    }

    #[test]
    fn leaving_direct_mode_drops_the_previous_picture() {
        let source = Source {
            sampling: (true, false),
            instance: 1,
            page: PageId(1),
            revision: 2,
            complex_effects: false,
        };
        let mut direct = Direct::new(source);
        direct.shown_zoom = Some(2.);
        let mut raster = Raster {
            extreme: Some(Box::new(direct)),
            ..Default::default()
        };
        assert_eq!(raster.shown_revision(), Some(2));
        assert!(raster
            .extreme_texture(
                &Context::default(),
                1,
                source.page,
                2,
                &View::default(),
                Rect::NOTHING,
                false,
                false,
                None,
                false,
                false
            )
            .is_none());
        assert!(!raster.has_picture());
        assert!(raster.shown_revision().is_none());
    }
}
