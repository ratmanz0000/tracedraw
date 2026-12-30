use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tracedraw_core::geometry::Rect as PageRect;

pub(super) struct MosaicMove {
    key: Key,
    area: PageRect,
    pieces: Vec<PanPiece>,
}

pub(super) struct MovedParts {
    base: MosaicMove,
    updates: Vec<(TextureHandle, MovePatch)>,
}

impl MosaicMove {
    /// Compute the two damage rectangles once, including the parts of sampled
    /// textures just outside the viewport. Such a texture can later re-enter
    /// the view, so every pixel on it must agree with the new revision.
    pub(super) fn paint(
        mut self,
        doc: Arc<Document>,
        page: PageId,
        opts: &RenderOptions,
        damage: [PageRect; 2],
        lut: Option<&ProofLut>,
        cancel: &AtomicBool,
    ) -> Option<MovedParts> {
        let sheet = self.pieces.iter().fold(self.area, |r, p| r.union(p.area));
        let z = opts.view.zoom;
        let pixel = |v: f64| {
            (v >= -0.001 && v <= f64::from(u32::MAX) && (v - v.round()).abs() < 0.001)
                .then(|| v.round() as u32)
        };
        let mut opts = opts.clone();
        opts.width = pixel(sheet.width() * z)?;
        opts.height = pixel(sheet.height() * z)?;
        if u64::from(opts.width) * u64::from(opts.height) > PAN_PATCH_PIXELS as u64 {
            return None;
        }
        opts.view.origin_x = -sheet.x0 * z;
        opts.view.origin_y = sheet.y1 * z;
        let stable = tracedraw_render::ProgressivePage::new_stable_pan(doc.clone(), page);
        let patches = move_patches(&doc, page, &opts, damage, lut, cancel, Some(&stable))?;
        let mut updates = Vec::new();
        for piece in &mut self.pieces {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let ax = pixel((piece.area.x0 - sheet.x0) * z)?;
            let ay = pixel((sheet.y1 - piece.area.y1) * z)?;
            let bounds = [
                ax,
                ay,
                ax.checked_add(piece.key.size.0)?,
                ay.checked_add(piece.key.size.1)?,
            ];
            for patch in &patches {
                let [x, y] = patch.at.map(|v| v as u32);
                let [w, h] = patch.pixels.resolution().map(|v| v as u32);
                if let Some([l, t, r, b]) = intersect_pan_bounds(bounds, [x, y, x + w, y + h]) {
                    let part = MovePatch {
                        at: [(l - ax) as usize, (t - ay) as usize],
                        pixels: crop_pan_viewport(&patch.pixels, [l - x, t - y, r - x, b - y])?,
                    };
                    apply_move_patches(
                        Arc::make_mut(&mut piece.pixels),
                        std::slice::from_ref(&part),
                    )?;
                    updates.push((piece.texture.clone(), part));
                }
            }
        }
        Some(MovedParts {
            base: self,
            updates,
        })
    }
}

impl Raster {
    pub(super) fn mosaic_move_for(
        &self,
        request: &Key,
        view: &View,
        ppp: f32,
    ) -> Option<MosaicMove> {
        let frame = self.composite_pan.as_ref()?;
        if self.picture_failed
            || !self.strict_sharp
            || frame.key.revision.checked_add(1) != Some(request.revision)
        {
            return None;
        }
        let mut updated = frame.key.clone();
        updated.revision = request.revision;
        if !exact_placement(&updated, request, frame.area, view, ppp)?
            .contains_rect(self.main_viewport?)
        {
            return None;
        }
        Some(MosaicMove {
            key: frame.key.clone(),
            area: frame.area,
            pieces: frame.pieces.clone(),
        })
    }

    pub(super) fn accept_moved_parts(
        &mut self,
        picture: MovedParts,
        request: &Key,
        filter: TextureOptions,
    ) -> bool {
        let MovedParts { mut base, updates } = picture;
        let Some(current) = &self.composite_pan else {
            return false;
        };
        if self.picture_failed
            || self.requested_picture.as_ref() != Some(request)
            || current.key != base.key
            || current.area != base.area
            || !current
                .pieces
                .iter()
                .map(|p| p.texture.id())
                .eq(base.pieces.iter().map(|p| p.texture.id()))
        {
            return false;
        }
        for p in &mut base.pieces {
            p.key.revision = request.revision;
        }
        let Some(primary) = base.pieces.first().cloned() else {
            return false;
        };
        for (mut texture, patch) in updates {
            texture.set_partial(patch.at, patch.pixels, filter);
        }
        base.key.revision = request.revision;
        self.levels.retain(|l| l.key.same_but_view(request, true));
        self.pan_regions
            .retain(|l| l.key.same_but_view(request, true));
        self.pan_fragments
            .retain(|p| p.key.same_but_view(request, true));
        self.install_pan_parts(&base.key, base.area, None, base.pieces, &primary);
        self.pan_viewport_request = Some(request.clone());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tracedraw_core::geometry::Size;
    use tracedraw_core::{Color, Fill, Shape, ShapeKind};

    #[test]
    fn moving_a_shape_across_resident_tiles_uploads_only_its_damage() {
        let ctx = Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(512.0, 128.0));
        let mut raster = Raster {
            strict_sharp: true,
            main_viewport: Some(screen),
            ..Default::default()
        };
        let mut doc = Document::new("move across tiles", Size::new(512.0, 128.0));
        let page = doc.pages[0].id;
        let old = PageRect::new(244.0, 50.0, 252.0, 58.0);
        let new = PageRect::new(260.0, 50.0, 268.0, 58.0);
        let mut shape = Shape::new(
            ShapeId(10),
            ShapeKind::Rect {
                rect: old,
                radius: 0.0,
                corners: None,
            },
        );
        shape.fill = Fill::Solid(Color::rgb8(19, 94, 181));
        shape.stroke = None;
        doc.pages[0].layers[0].shapes.push(shape);
        let doc = Arc::new(doc);
        let key = Key {
            revision: 0,
            page,
            zoom: 1.0,
            ppp: 1.0,
            offset: egui::vec2(0.0, 128.0),
            size: (512, 128),
            draft: false,
            quality: ViewQuality::default(),
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: true,
            proof: false,
            focus: None,
            pixels: None,
        };
        let opts = RenderOptions {
            width: 512,
            height: 128,
            view: ViewTransform {
                zoom: 1.0,
                origin_x: 0.0,
                origin_y: 128.0,
                stretch_y: 1.0,
            },
            ..Default::default()
        };
        let area = PageRect::new(0.0, 0.0, 512.0, 128.0);
        let view = View {
            zoom: 1.0,
            origin: egui::pos2(0.0, 128.0),
        };
        let bounds = [0, 0, 512, 128];
        let cancel = AtomicBool::new(false);
        let render = |doc: &Arc<Document>| {
            let parts = RefCell::new(Vec::new());
            let prepared = tracedraw_render::ProgressivePage::new_stable_pan(doc.clone(), page);
            tracedraw_render::visit_pan_chunks_in_viewport(
                doc,
                page,
                &opts,
                &[bounds],
                &cancel,
                Some(&prepared),
                bounds,
                |at, pm| {
                    parts.borrow_mut().push((at, try_to_image(&pm, None)?));
                    Some(())
                },
            )
            .unwrap();
            parts.into_inner()
        };
        let mut pieces = Vec::new();
        let _ = crate::raster::test_frame(&ctx, egui::RawInput::default(), |_| {
            pieces.clear();
            for ([x, y], tile) in render(&doc) {
                let [w, h] = tile.resolution().map(|v| v as u32);
                let (piece_key, rect) =
                    pan_viewport_geometry(&key, area, [x, y, x + w, y + h], 1.0).unwrap();
                let pixels = Arc::new(tile);
                pieces.push(PanPiece {
                    key: piece_key,
                    area: rect,
                    texture: ctx.load_texture("tile", pixels.clone(), CANVAS_FILTER),
                    pixels,
                });
            }
        });
        assert!(pieces.len() >= 2);
        let primary = pieces[0].clone();
        let mut gpu: std::collections::HashMap<_, _> = pieces
            .iter()
            .map(|p| (p.texture.id(), (*p.pixels).clone()))
            .collect();
        raster.install_pan_parts(&key, area, None, pieces, &primary);
        let mut changed = (*doc).clone();
        changed.pages[0].layers[0].shapes[0].transform = Affine::translate((16.0, 0.0));
        let changed = Arc::new(changed);
        let mut request = key.clone();
        request.revision += 1;
        raster.requested_picture = Some(request.clone());
        let seed = raster
            .mosaic_move_for(&request, &view, 1.0)
            .expect("retain exact composed seed");
        let update = seed
            .paint(changed.clone(), page, &opts, [old, new], None, &cancel)
            .expect("damage patch");
        let mut update = Some(update);
        let out = crate::raster::test_frame(&ctx, egui::RawInput::default(), |_| {
            if let Some(update) = update.take() {
                assert!(raster.accept_moved_parts(update, &request, CANVAS_FILTER));
            }
        });
        let deltas = out
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| **id != TextureId::default());
        let mut uploaded = 0;
        for (id, patches) in deltas {
            let target = gpu.get_mut(id).expect("only existing textures patched");
            for patch in patches {
                let at = patch.pos.expect("must be a partial upload");
                let egui::ImageData::Color(image) = &patch.image;
                apply_move_patches(
                    target,
                    &[MovePatch {
                        at,
                        pixels: (**image).clone(),
                    }],
                )
                .unwrap();
                uploaded += patch.image.width() * patch.image.height();
            }
        }
        assert_eq!(uploaded, 2 * 16 * 16);
        let resident = &raster.composite_pan.as_ref().unwrap().pieces;
        for ((_, reference), piece) in render(&changed).into_iter().zip(resident) {
            assert_eq!(reference, *piece.pixels);
            assert_eq!(&reference, gpu.get(&piece.texture.id()).unwrap());
        }
    }
}
