use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tracedraw_core::geometry::Rect as PageRect;

type Bounds = [u32; 4];

/// Subtract one resident rectangle on the physical pixel grid.
fn subtract(holes: &mut Vec<Bounds>, cut: Bounds) -> Vec<Bounds> {
    let mut used = Vec::new();
    let mut next = Vec::new();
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
    *holes = next;
    used
}

fn placement(piece: &PanPiece, key: &Key, view: ViewTransform) -> Option<[i64; 2]> {
    if piece.key.zoom != key.zoom || !piece.key.same_but_view(key, true) {
        return None;
    }
    let x = view.origin_x + piece.area.x0 * view.zoom;
    let y = view.origin_y - piece.area.y1 * view.zoom;
    let [w, h] = piece.pixels.size;
    let aligned = |a: f64, b: f64| (a - b).abs() < 0.001;
    (aligned(x, x.round())
        && aligned(y, y.round())
        && aligned(piece.area.width() * view.zoom, w as f64)
        && aligned(piece.area.height() * view.zoom, h as f64))
    .then(|| [x.round() as i64, y.round() as i64])
}

struct CopyRect {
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
        || r > target.size[0]
        || b > target.size[1]
        || x.checked_add(r - l)? > src.size[0]
        || y.checked_add(b - t)? > src.size[1]
    {
        return None;
    }
    for row in 0..b - t {
        let i = (y + row) * src.size[0] + x;
        let j = (t + row) * target.size[0] + l;
        target
            .pixels
            .get_mut(j..j + r - l)?
            .copy_from_slice(src.pixels.get(i..i + r - l)?);
    }
    Some(())
}

pub(super) struct Plan {
    pub(super) pieces: Vec<PanPiece>,
    holes: Vec<Bounds>,
    copies: Vec<CopyRect>,
    bounds: Bounds,
}

impl Plan {
    fn empty(bounds: Bounds) -> Self {
        Self {
            pieces: Vec::new(),
            holes: vec![bounds],
            copies: Vec::new(),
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
        let [w, h] = piece.pixels.size;
        let clip = |v: i64| v.clamp(0, i64::from(u32::MAX)) as u32;
        let used = subtract(
            &mut self.holes,
            [
                clip(x),
                clip(y),
                clip(x.saturating_add(w as i64)),
                clip(y.saturating_add(h as i64)),
            ],
        );
        if used.is_empty() {
            return;
        }
        self.pieces.push(piece.clone());
        for dst in used {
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
        Self::for_view(raster, key, opts.view, bounds)
    }

    fn for_view(raster: &Raster, key: &Key, view: ViewTransform, bounds: Bounds) -> Self {
        let mut plan = Self::empty(bounds);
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
        self,
        doc: &Document,
        page: PageId,
        opts: &RenderOptions,
        prepared: Option<&tracedraw_render::ProgressivePage>,
        lut: Option<&ProofLut>,
        cancel: &AtomicBool,
        direction: egui::Vec2,
        zoom_landing: bool,
        ready: impl Fn([u32; 2], ColorImage),
        viewport_ready: impl Fn(Bounds, Option<Bounds>, ColorImage) -> bool,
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
        let mut image = transparent_picture([(r - l) as usize, (b - t) as usize])?;
        for copy in &self.copies {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let [x, y, r, b] = copy.dst;
            copy_rect(
                &copy.pixels,
                copy.src,
                &mut image,
                [x - l, y - t, r - l, b - t],
            )?;
        }
        // The renderer bounds each batch of patch requests. One fragmented view
        // can have more holes without requiring a full-frame fallback.
        for (index, batch) in self.holes.chunks(24).enumerate() {
            let visit = if zoom_landing && index == 0 {
                tracedraw_render::visit_zoom_chunks_in_viewport
            } else {
                tracedraw_render::visit_pan_chunks_in_viewport
            };
            visit(
                doc,
                page,
                opts,
                batch,
                cancel,
                prepared,
                self.bounds,
                |[x, y]: [u32; 2], pixmap: tiny_skia::Pixmap| {
                    let patch = try_to_image(&pixmap, lut)?;
                    copy_rect(
                        &patch,
                        [0, 0],
                        &mut image,
                        [
                            x - l,
                            y - t,
                            x - l + pixmap.width(),
                            y - t + pixmap.height(),
                        ],
                    )?;
                    ready([x, y], patch);
                    Some(())
                },
            )?;
        }
        let reused = self
            .copies
            .first()
            .filter(|_| self.copies.len() == 1)
            .map(|c| c.dst);
        if cancel.load(Ordering::Relaxed) || !viewport_ready(self.bounds, reused, image) {
            return None;
        }
        if direction != egui::Vec2::ZERO && !cancel.load(Ordering::Relaxed) {
            let size = [opts.width, opts.height];
            let ahead =
                directional_pan_reserve(&[[0, 0, size[0], size[1]]], self.bounds, size, direction);
            if !ahead.is_empty() {
                let _ = tracedraw_render::visit_pan_chunks_in_viewport(
                    doc,
                    page,
                    opts,
                    &ahead,
                    cancel,
                    prepared,
                    self.bounds,
                    |_, _| Some(()),
                );
            }
        }
        Some(PanPicture::ViewportOnly)
    }
}

impl Raster {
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
            origin_x: f64::from(((view.origin.x - screen.min.x) * ppp).round()),
            origin_y: f64::from(((view.origin.y - screen.min.y) * ppp).round()),
            stretch_y: 1.0,
        };
        let mut plan = Plan::for_view(self, key, vt, [0, 0, w, h]);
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
        self.trim_pan_fragments();
    }

    pub(super) fn trim_pan_fragments(&mut self) {
        let limit = match self.retention_budget {
            RetentionBudget::Critical => 0,
            RetentionBudget::Reduced => 8 << 20,
            RetentionBudget::Spacious => 64 << 20,
            _ => (KEPT_TEXTURE_BYTES / 3) as usize,
        };
        let mut bytes = 0usize;
        let count = self
            .pan_fragments
            .iter()
            .rev()
            .take(ZOOM_BAND_LIMIT)
            .take_while(|p| {
                bytes = bytes.saturating_add(p.pixels.pixels.len().saturating_mul(8));
                bytes <= limit
            })
            .count();
        let removed = self.pan_fragments.len() - count;
        if removed > 0 && edge_trace_enabled() {
            self.edge_trace.fragment_evictions += removed as u64;
            log::info!(target: "tracedraw::edge_trace", "fragment evictions={removed} limit={limit}");
        }
        self.pan_fragments.drain(..removed);
    }

    pub(super) fn commit_pan_parts(
        &mut self,
        ctx: &Context,
        image: ColorImage,
        filter: TextureOptions,
        key: &Key,
        area: PageRect,
        ppp: f32,
        parts: Vec<PanPiece>,
    ) -> Result<(), ColorImage> {
        let (w, h) = key.size;
        if image.size != [w as usize, h as usize] || w == 0 || h == 0 {
            return Err(image);
        }
        let view = ViewTransform {
            zoom: f64::from(w) / area.width(),
            origin_x: -area.x0 * f64::from(w) / area.width(),
            origin_y: area.y1 * f64::from(h) / area.height(),
            stretch_y: 1.0,
        };
        let mut plan = Plan::empty([0, 0, w, h]);
        for piece in &parts {
            plan.include(piece, key, view);
        }
        let mut pieces = plan.pieces;
        let side = ctx.input(|i| i.max_texture_side).max(1);
        if pieces.is_empty() && image.size.iter().all(|size| *size <= side) {
            let pixels = Arc::new(image);
            let texture = ctx.load_texture("pan viewport", pixels.clone(), filter);
            let primary = PanPiece {
                key: key.clone(),
                area,
                pixels,
                texture,
            };
            if edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace", "pan commit upload ms={} bytes={} pieces=1",
                    edge_trace_ms(), primary.pixels.pixels.len() * 4);
            }
            self.install_pan_parts(key, area, None, vec![primary.clone()], &primary);
            return Ok(());
        }
        // An unconsumed or dropped notification is harmless: the final CPU
        // viewport fills precisely the remaining holes in the resident mosaic.
        let mut pending = Vec::new();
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
                    let Some(patch) = crop_pan_viewport(&image, bounds) else {
                        return Err(image);
                    };
                    pending.push((piece_key, rect, Arc::new(patch)));
                }
            }
        }
        if edge_trace_enabled() {
            let bytes: usize = pending.iter().map(|(_, _, p)| p.pixels.len() * 4).sum();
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
        self.install_pan_parts(key, area, Some(image), pieces, &primary);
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
            self.remember_pan_parts(obsolete);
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
                    self.remember_pan_parts(vec![piece]);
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
        for (row, line) in image.pixels.chunks_exact_mut(width).enumerate() {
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
                    bands: Some(bands),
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
                    image: pixels(0, 8, 6),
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
            bands: Some(bands),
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
                image: pixels(4, 8, 6),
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
                pixels(piece.area.x0 as usize, piece.pixels.size[0], 6)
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
