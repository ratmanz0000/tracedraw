//! Reverse references that can turn a translation into a text edit.
//! Unrelated paragraph frames contribute no entries. Translation does not
//! change containment, stacking order or reference IDs.

use crate::{Document, Fill, Shape, ShapeId, ShapeKind};
use std::collections::HashSet;

#[derive(Debug, Default)]
pub(super) struct Index {
    revision: Option<u64>,
    sources: HashSet<ShapeId>,
    has_frames: bool,
}

impl Index {
    pub(super) fn prepare(&mut self, doc: &Document, revision: u64) {
        if self.revision == Some(revision) {
            return;
        }
        self.sources.clear();
        self.has_frames = false;
        for layer in doc.all_layers() {
            self.visit(&layer.shapes);
        }
        self.revision = Some(revision);
    }

    fn visit(&mut self, shapes: &[Shape]) {
        for shape in shapes {
            match &shape.kind {
                ShapeKind::Text {
                    frame,
                    para,
                    on_path,
                    ..
                } => {
                    if let Some(source) = on_path.as_ref().and_then(|p| p.source) {
                        self.sources.insert(source.shape);
                    }
                    if frame.is_some() && on_path.is_none() {
                        self.has_frames = true;
                        if let Some(id) = para.inside {
                            self.sources.insert(id);
                        }
                    }
                }
                ShapeKind::Group { children } => self.visit(children),
                ShapeKind::ClipFrame { frame, contents } => {
                    self.visit(std::slice::from_ref(frame.as_ref()));
                    self.visit(contents);
                }
                _ => {}
            }
        }
    }

    pub(super) fn advance(&mut self, revision: u64) {
        // Undo may follow an unrelated snapshot swap. Never promote a stale
        // index across that discontinuity.
        if self.revision.and_then(|r| r.checked_add(1)) == Some(revision) {
            self.revision = Some(revision);
        }
    }

    pub(super) fn allows(&self, s: &Shape) -> bool {
        if (s.wrap_text && self.has_frames)
            || self.sources.contains(&s.id)
            || !s.effects.is_empty()
            || !s.parked_effects.is_empty()
            || matches!(s.fill, Fill::Fountain(_))
        {
            return false;
        }
        match &s.kind {
            ShapeKind::Group { children } => children.iter().all(|c| self.allows(c)),
            ShapeKind::ClipFrame { .. } => false,
            ShapeKind::Text { frame, on_path, .. } => {
                frame.is_none()
                    && on_path.as_ref().is_none_or(|p| p.source.is_none())
                    && s.content_link.is_none()
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Affine, Command, Document, Engine, Point, Rect, Shape, ShapeId, ShapeKind, Size};

    #[test]
    fn map_group_ignores_unrelated_frames_but_keeps_child_dependencies() {
        let mut doc = Document::default();
        let group = ShapeId(160107);
        let child = ShapeId(79691);
        let polygon = |id, points| {
            Shape::new(
                id,
                ShapeKind::Polygon {
                    rect: Rect::new(607., 598., 609., 600.),
                    points,
                    sharpness: 0.,
                    complex: None,
                    twist: 0.,
                    bend: 0.,
                },
            )
        };
        let children = vec![polygon(child, 5), polygon(ShapeId(79693), 6)];
        let mut frame = Shape::new(
            ShapeId(2),
            ShapeKind::Text {
                spans: vec![crate::document::TextSpan::new("label", "Sans", 12.)],
                origin: Point::new(0., 0.),
                frame: Some(Size::new(10., 10.)),
                align: crate::document::TextAlign::Left,
                para: Default::default(),
                on_path: None,
            },
        );
        doc.pages[0].layers[0].shapes = vec![
            Shape::new(group, ShapeKind::Group { children }),
            frame.clone(),
        ];
        let mut engine = Engine::new(doc);
        let old = engine.document().clone();
        let ptr = engine.document().pages[0].layers[0].shapes.as_ptr();
        let cmd = Command::TransformShapes {
            shapes: vec![group],
            transform: Affine::translate((0.24, -0.07)),
        };
        engine.run(&cmd).unwrap();
        assert_eq!(engine.undo_move_target(), Some(group));
        engine.undo().unwrap();
        assert_eq!(engine.document(), &old);
        engine.redo().unwrap();
        assert_eq!(engine.document().pages[0].layers[0].shapes.as_ptr(), ptr);
        if let ShapeKind::Text { para, .. } = &mut frame.kind {
            para.inside = Some(child);
        }
        let mut linked = old;
        linked.pages[0].layers[0].shapes[1] = frame;
        engine.replace(linked);
        assert!(!engine.can_compact_move(group));
    }
}
