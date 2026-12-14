//! Direct presentation of the GPU layers. Only the main canvas enters here.
use super::{
    whole_device_pixels, Context, Document, PageId, Raster, Rect, TextureId, View, ViewTransform,
};
use crate::extreme_gpu;
use egui::{pos2, vec2, Color32, Painter};
use std::sync::{Arc, Weak};

#[derive(PartialEq, Eq, Clone, Copy)]
struct Source {
    instance: u64,
    page: PageId,
    revision: u64,
    complex_effects: bool,
}

pub(super) struct Direct {
    source: Source,
    canvas: extreme_gpu::Canvas,
    background: Option<(Weak<Document>, Raster)>,
    pub(super) shown_zoom: Option<f32>,
}

pub(crate) struct Frame {
    background: Vec<Piece>,
    top: TextureId,
    at: Rect,
}

struct Piece {
    id: TextureId,
    at: Rect,
    uv: Rect,
    clip: Rect,
}

impl Frame {
    pub(crate) fn paint(self, painter: &Painter, viewport: Rect) {
        let painter = painter.with_clip_rect(viewport);
        for piece in self.background {
            painter
                .with_clip_rect(piece.clip)
                .image(piece.id, piece.at, piece.uv, Color32::WHITE);
        }
        let full = Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.));
        painter.image(self.top, self.at, full, Color32::WHITE);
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
fn project(view: &View, screen: Rect, ppp: f32, actual: ViewTransform) -> Rect {
    let now = camera(view, screen, ppp);
    let ratio = now.zoom / actual.zoom;
    let offset = vec2(
        (now.origin_x - actual.origin_x * ratio) as f32,
        (now.origin_y - actual.origin_y * ratio) as f32,
    );
    Rect::from_min_size(screen.min + offset / ppp, screen.size() * ratio as f32)
}

impl Direct {
    fn new(source: Source) -> Self {
        Self {
            source,
            canvas: Default::default(),
            background: None,
            shown_zoom: None,
        }
    }

    fn frame(
        &mut self,
        ctx: &Context,
        doc: &Arc<Document>,
        view: &View,
        rect: Rect,
        owner: &Raster,
    ) -> Option<(Frame, f32)> {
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
        let (top, actual) = self.canvas.texture(
            ctx,
            doc,
            page,
            revision,
            width,
            height,
            camera(target, screen, ppp),
        )?;
        let mut background = Vec::new();
        if let Some(base) = self.canvas.underlay() {
            // Keep the lower layers' worker, pan cache and snapshot separate
            // from the full CPU fallback, even when the revision is identical.
            let weak = Arc::downgrade(base);
            if self
                .background
                .as_ref()
                .is_some_and(|(old, _)| !old.ptr_eq(&weak))
            {
                self.background = None;
            }
            let (_, raster) = self
                .background
                .get_or_insert_with(|| (weak, Raster::default()));
            raster.main_viewport = Some(rect);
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
            let (tex, at) = picture?;
            if raster.picture_failed || raster.shown_revision() != Some(revision) {
                return None;
            }
            let at = raster.align_pan_picture(tex, at, view, ppp);
            // A reused pan can have multiple textures. Paint each pixel only
            // once, otherwise translucent edges darken at strip boundaries.
            let covered = raster.paint_other_pieces(tex, view, ppp, rect, &[], |id, at, clip| {
                background.push(Piece {
                    id,
                    at,
                    clip,
                    uv: raster.picture_uv(id),
                });
            });
            let uv = raster.picture_uv(tex);
            if covered.is_empty() {
                background.push(Piece {
                    id: tex,
                    at,
                    clip: rect,
                    uv,
                });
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
        } else {
            self.background = None;
        }
        let at = project(view, screen, ppp, actual);
        Some((
            Frame {
                background,
                top,
                at,
            },
            actual.zoom as f32 / ppp,
        ))
    }
}

impl Raster {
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
    ) -> Option<Frame> {
        let source = Source {
            instance,
            page,
            revision,
            complex_effects,
        };
        let previous = self.extreme.take();
        if !eligible
            || self.live_region.is_some()
            || self.defer
            || self.follows_zoom
            || !extreme_gpu::enabled()
        {
            return None;
        }
        let doc = self.snapshot.as_ref()?;
        let mut direct = previous
            .filter(|d| d.source == source)
            .unwrap_or_else(|| Box::new(Direct::new(source)));
        let frame = direct.frame(ctx, doc, view, rect, self);
        let zoom = frame.as_ref().map(|(_, zoom)| *zoom);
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
        view.zoom = 8.;
        view.origin += vec2(3., -5.);
        let at = project(&view, rect, 2., actual);
        assert_eq!(at.min + vec2(60., 120.), view.origin);
        assert_eq!(at.size(), rect.size() * 2.);
    }

    #[test]
    fn leaving_direct_mode_drops_the_previous_picture() {
        let source = Source {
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
                false
            )
            .is_none());
        assert!(!raster.has_picture());
        assert!(raster.shown_revision().is_none());
    }
}
