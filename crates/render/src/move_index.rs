use super::*;
use std::sync::{Arc, OnceLock, atomic::AtomicBool};

/// Disable geometry transfers without changing the renderer or its pixel cache.
pub fn move_index_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("TRACEDRAW_MOVE_INDEX").is_none_or(|v| v != "0"))
}

impl ProgressivePage {
    /// Read the exact snapshot used to prepare these bounds.
    pub fn move_document(&self) -> &Document {
        &self.document
    }

    /// Transfer only geometry from an idle predecessor. The caller must have
    /// verified a single translation, including unchanged document resources.
    /// Tile pixels, backdrop, strokes and address-based caches stay snapshot local.
    pub fn reuse_translation(&self, previous: Arc<Self>, id: ShapeId, cancel: &AtomicBool) -> bool {
        move_index_enabled() && self.transfer_move(previous, id, cancel).is_some()
    }

    fn transfer_move(&self, previous: Arc<Self>, id: ShapeId, cancel: &AtomicBool) -> Option<()> {
        if self.bounds.get().is_some()
            || self.pan_index.get().is_some()
            || self.page != previous.page
            || is_cancelled(Some(cancel))
            || self.document.symbols != previous.document.symbols
        {
            return None;
        }
        let mut old = Arc::try_unwrap(previous).ok()?;
        let mut boxes = old.bounds.take()?;
        if boxes.index_contours != self.stable_pan.is_some() {
            return None;
        }
        let mut index = old.pan_index.take();
        let layers = self.layers()?;
        let before = old.layers()?;
        if layers.len() != before.len() {
            return None;
        }
        let mut moved = None;
        for (l, (a, b)) in before.iter().zip(&layers).enumerate() {
            if a.id != b.id || a.visible != b.visible || a.shapes.len() != b.shapes.len() {
                return None;
            }
            for (i, (first, next)) in a.shapes.iter().zip(&b.shapes).enumerate() {
                if i % 256 == 0 && is_cancelled(Some(cancel)) {
                    return None;
                }
                if next.id != id {
                    if first != next {
                        return None;
                    }
                    continue;
                }
                if moved.is_some() || !b.visible || !simple(next) {
                    return None;
                }
                let mut expected = first.clone();
                let [a, b, c, d, _, _] = first.transform.as_coeffs();
                let [e, f, g, h, x, y] = next.transform.as_coeffs();
                if [a, b, c, d] != [e, f, g, h] || !x.is_finite() || !y.is_finite() {
                    return None;
                }
                expected.transform = next.transform;
                if &expected != next {
                    return None;
                }
                moved = Some(((l, i), next));
            }
        }
        let (pos, shape) = moved?;
        let layer = layers.get(pos.0)?;
        let prior = boxes.top.get(&layer.id)?.get(pos.1).copied().flatten()?;
        let Reach::Inside(rect) =
            bounds_walk(shape, Affine::IDENTITY, &mut boxes, &self.document.symbols)
        else {
            return None;
        };
        if !rect.is_finite() || is_cancelled(Some(cancel)) {
            return None;
        }
        *boxes.top.get_mut(&layer.id)?.get_mut(pos.1)? = Some(rect);
        boxes.indexed_extent = Some(boxes.indexed_extent.map_or(rect, |r| r.union(rect)));
        boxes.contours = None;
        boxes.tables.clear();
        boxes.text_keys.clear();
        boxes.contour_casts.clear();
        if let Some(tree) = index.as_mut() {
            tree.root.as_mut()?.relocate(pos, prior, rect)?;
        }
        self.bounds.set(boxes).ok()?;
        if let Some(tree) = index {
            let _ = self.pan_index.set(tree);
        }
        Some(())
    }
}

fn simple(shape: &Shape) -> bool {
    shape.visible
        && shape.shadow.is_none()
        && shape.effects.is_empty()
        && shape.raster_fx.is_none()
        && shape.opacity_mask.is_none()
        && !shape.wrap_text
        && match &shape.kind {
            ShapeKind::Group { children } => children.iter().all(simple),
            ShapeKind::Rect { .. } | ShapeKind::Ellipse { .. } | ShapeKind::Polygon { .. } => true,
            _ => false,
        }
}

impl PanTree {
    fn relocate(&mut self, pos: PaintPosition, old: Rect, new: Rect) -> Option<()> {
        match self {
            Self::Spatial(node) => node.relocate(pos, old, new),
            Self::Packed { blocks, entries } => {
                // Packed entries retain layer and paint order.
                let i = entries.binary_search_by_key(&pos, |entry| entry.1).ok()?;
                let block = i / Self::BLOCK;
                entries.get_mut(i)?.0 = new;
                *blocks.get_mut(block)? = entries
                    .get(block * Self::BLOCK..)?
                    .iter()
                    .take(Self::BLOCK)
                    .map(|entry| entry.0)
                    .reduce(|a, b| a.union(b))?;
                Some(())
            }
        }
    }
}

impl PanNode {
    fn relocate(&mut self, pos: PaintPosition, old: Rect, new: Rect) -> Option<()> {
        if disjoint(self.bounds, old) {
            return None;
        }
        if let Some(children) = &mut self.children {
            children
                .iter_mut()
                .find_map(|child| child.relocate(pos, old, new))?;
            self.bounds = children
                .iter()
                .map(|child| child.bounds)
                .reduce(|a, b| a.union(b))?;
        } else {
            self.entries.iter_mut().find(|entry| entry.1 == pos)?.0 = new;
            self.bounds = self
                .entries
                .iter()
                .map(|entry| entry.0)
                .reduce(|a, b| a.union(b))?;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_index_flat_group_and_sibling_edit() {
        let mut doc = Document::default();
        let page = doc.pages[0].id;
        let new_rect = |id| {
            Shape::new(
                tracedraw_core::ShapeId(id),
                ShapeKind::Rect {
                    rect: Rect::new(0., 0., 3., 4.),
                    radius: 0.,
                    corners: None,
                },
            )
        };
        let id = tracedraw_core::ShapeId(500);
        let group = Shape::new(
            id,
            ShapeKind::Group {
                children: vec![new_rect(501)],
            },
        );
        doc.pages[0].layers[0].shapes = vec![group, new_rect(502)];
        let old = Arc::new(ProgressivePage::new(Arc::new(doc.clone()), page));
        let cancel = AtomicBool::new(false);
        {
            let layers = old.layers().unwrap();
            let boxes = prepare_page_boxes(&layers, None, None, &[], false).unwrap();
            let index = PanIndex::new(&layers, &boxes, &[], &cancel).unwrap();
            assert!(old.bounds.set(boxes).is_ok());
            assert!(old.pan_index.set(index).is_ok());
        }
        doc.pages[0].layers[0].shapes[0].transform = Affine::translate((100., 0.));
        let next = Arc::new(ProgressivePage::new(Arc::new(doc.clone()), page));
        assert!(next.transfer_move(old, id, &cancel).is_some());
        {
            let layers = next.layers().unwrap();
            let full = prepare_page_boxes(&layers, None, None, &[], false).unwrap();
            let moved = next.bounds.get().unwrap();
            assert_eq!(full.boxes, moved.boxes);
            assert_eq!(full.top, moved.top);
            assert_eq!(full.reach, moved.reach);
            let tree = next.pan_index.get().unwrap().root.as_ref().unwrap();
            let mut hits = Vec::new();
            tree.query(Rect::new(100., 1., 102., 2.), &mut hits);
            assert_eq!(hits, vec![(0, 0)]);
            hits.clear();
            tree.query(Rect::new(0., 1., 2., 2.), &mut hits);
            assert_eq!(hits, vec![(0, 1)]);
        }
        doc.pages[0].layers[0].shapes[1].visible = false;
        let other = ProgressivePage::new(Arc::new(doc), page);
        assert!(other.transfer_move(next, id, &cancel).is_none());
        assert!(other.bounds.get().is_none());
    }

    #[test]
    fn move_index_refits_packed_and_spatial_ancestors() {
        for n in [80, 4096] {
            let rect = |i: usize| Rect::new(i as f64, i as f64, i as f64 + 0.5, i as f64 + 0.5);
            let mut tree = PanTree::new((0..n).map(|i| (rect(i), (0, i))).collect()).unwrap();
            let mut hits = Vec::new();
            tree.relocate((0, 35), rect(35), rect(n + 1)).unwrap();
            tree.query(rect(35), &mut hits);
            assert!(hits.is_empty());
            tree.query(rect(n + 1), &mut hits);
            assert_eq!(hits, vec![(0, 35)]);
        }
    }
}
