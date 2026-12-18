//! Small groups on one layer move existing objects in place. The history
//! keeps only their original slots and the group's two stable identities.

use super::{Engine, HistoryEntry, HistoryState};
use crate::document::Uid;
use crate::{Command, Document, LayerId, Shape, ShapeId, ShapeKind};

#[derive(Clone, Debug)]
pub(super) struct Group {
    layer: LayerId,
    first: usize,
    rest: Vec<usize>,
    id: ShapeId,
    uid: Uid,
}

fn group(id: ShapeId, children: Vec<Shape>) -> Shape {
    let mut shape = Shape::new(id, ShapeKind::Group { children });
    shape.stroke = None;
    shape
}

impl Group {
    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.rest.capacity() * std::mem::size_of::<usize>()
    }

    /// Only handles small sets: repeated shifts must stay bounded. The
    /// general command extracts larger selections in one linear pass.
    fn prepare(doc: &Document, ids: &[ShapeId], id: ShapeId, uid: Uid) -> Option<Self> {
        if !(2..=8).contains(&ids.len()) {
            return None;
        }
        let mut slots = ids.iter().map(|s| doc.locate(*s).ok()).collect::<Option<Vec<_>>>()?;
        slots.sort_unstable();
        let (&(layer, first), tail) = slots.split_first()?;
        // A malformed drawing may use the same layer ID more than once.
        // A slot is only a reversible address when its layer is unique.
        if doc.all_layers().filter(|l| l.id == layer).count() != 1 {
            return None;
        }
        if tail.iter().any(|(l, _)| *l != layer) || slots.windows(2).any(|w| w.first() == w.last()) {
            return None;
        }
        let shapes = &doc.layer(layer).ok()?.shapes;
        for (_, pos) in &slots {
            let s = shapes.get(*pos)?;
            if s.wrap_text || matches!(s.kind, ShapeKind::Text { .. }
                | ShapeKind::Group { .. } | ShapeKind::ClipFrame { .. })
            {
                return None;
            }
        }
        // Check the same identities and dependencies that settling an
        // ordinary edit would visit. A frame unrelated to these objects
        // keeps its obstacles and their relative stacking order.
        fn safe(s: &Shape, ids: &[ShapeId], id: ShapeId, uid: Uid, hits: &mut usize) -> bool {
            if s.id == id || s.uid == Some(uid) {
                return false;
            }
            *hits += usize::from(ids.contains(&s.id));
            match &s.kind {
                ShapeKind::Text { para, on_path, .. } => {
                    s.content_link.is_none()
                        && on_path.as_ref().is_none_or(|p| p.source.is_none())
                        && para.inside.is_none_or(|i| i != id && !ids.contains(&i))
                }
                ShapeKind::Group { children } => children.iter().all(|c| safe(c, ids, id, uid, hits)),
                ShapeKind::ClipFrame { frame, contents } => {
                    safe(frame, ids, id, uid, hits)
                        && contents.iter().all(|c| safe(c, ids, id, uid, hits))
                }
                _ => true,
            }
        }
        let mut hits = 0;
        if !doc.all_layers().flat_map(|l| &l.shapes).chain(doc.symbols.iter().map(|s| &s.shape))
            .all(|s| safe(s, ids, id, uid, &mut hits)) || hits != ids.len()
        {
            return None;
        }
        Some(Self { layer, first, rest: tail.iter().map(|(_, i)| *i).collect(), id, uid })
    }

    /// A script can also submit arbitrary Delete/Add/Reorder sequences.
    /// Require the same layer, order, children and default group attributes.
    fn matches_script(&self, doc: &Document, layer: LayerId, shape: &Shape, index: usize) -> bool {
        if layer != self.layer || index != self.first || shape.id != self.id {
            return false;
        }
        let Ok(layer) = doc.layer(layer) else { return false };
        let children = std::iter::once(self.first).chain(self.rest.iter().copied())
            .filter_map(|i| layer.shapes.get(i).cloned()).collect();
        *shape == group(self.id, children)
    }

    /// Internal history always refers to the same layer positions. The
    /// caller expands this step before coalescing any other edit with it.
    pub(super) fn swap(&self, doc: &mut Document) {
        let Ok(layer) = doc.layer_mut(self.layer) else { return };
        let shapes = &mut layer.shapes;
        let Some(slot) = shapes.get_mut(self.first) else { return };
        if slot.id == self.id {
            let ShapeKind::Group { children } = &mut slot.kind else { return };
            let mut members = std::mem::take(children).into_iter();
            let Some(first) = members.next() else { return };
            *slot = first;
            for (&pos, member) in self.rest.iter().zip(members) {
                shapes.insert(pos, member);
            }
        } else {
            let mut shell = group(self.id, Vec::new());
            shell.uid = Some(self.uid);
            let first = std::mem::replace(slot, shell);
            let mut children = Vec::with_capacity(self.rest.len() + 1);
            for &pos in self.rest.iter().rev() {
                children.push(shapes.remove(pos));
            }
            children.push(first);
            children.reverse();
            if let Some(slot) = shapes.get_mut(self.first) {
                slot.kind = ShapeKind::Group { children };
            }
        }
    }
}

impl Engine {
    pub(super) fn try_group(&mut self, label: &'static str, commands: &[Command]) -> bool {
        let (members, script) = match commands {
            [Command::Group { shapes }] => (shapes, None),
            [Command::DeleteShapes { shapes }, Command::AddShape { layer, shape },
                Command::Reorder { layer: dest, shape: target, index }]
                if layer == dest && shape.id == *target =>
                (shapes, Some((*layer, shape, *index))),
            _ => return false,
        };
        let mut uid_state = self.uid_state;
        let uid = Uid::next(&mut uid_state);
        let id = ShapeId(self.ids().peek_next());
        let Some(plan) = Group::prepare(&self.doc, members, id, uid) else { return false };
        if let Some((layer, shape, index)) = script {
            if members.iter().any(|s| *s >= id)
                || !plan.matches_script(&self.doc, layer, shape, index)
            {
                return false;
            }
        }
        let doc = self.doc_mut();
        doc.ids_mut().reserve(id.raw());
        plan.swap(doc);
        self.uid_state = uid_state;
        self.undone_bytes = None;
        let bytes = self.group_bytes(&plan);
        self.undo.push(HistoryEntry {
            label, id: self.next_step, other: HistoryState::Group(Box::new(plan)), bytes,
        });
        self.next_step += 1;
        self.finish_step();
        self.single_shape_run = None;
        true
    }

    pub(super) fn group_bytes(&self, plan: &Group) -> usize {
        let entry = self.compact_bytes();
        if entry == 0 { 0 } else { entry + plan.bytes() }
    }

    /// The group removed by the next compact undo. All its children
    /// already exist unchanged, so none become newly edited objects.
    pub fn undo_group_target(&self) -> Option<ShapeId> {
        match &self.undo.last()?.other {
            HistoryState::Group(g) => Some(g.id),
            _ => None,
        }
    }

    /// The only new object created by redoing an isolated grouping.
    pub fn redo_group_target(&self) -> Option<ShapeId> {
        match &self.redo.last().or_else(|| self.held_redo().last())?.other {
            HistoryState::Group(g) => Some(g.id),
            _ => None,
        }
    }

    /// The layer and first affected position of an isolated group commit.
    /// Earlier positions and all ungrouped objects retain their geometry.
    pub fn compact_group_since(&self, revision: u64) -> Option<(LayerId, usize)> {
        if revision.checked_add(1) != Some(self.revision) || !self.at_recorded_step() {
            return None;
        }
        match &self.undo.last()?.other {
            HistoryState::Group(g) => Some((g.layer, g.first)),
            _ => None,
        }
    }

    /// Borrow an existing pre-edit snapshot for cache validation. Holding
    /// an extra Arc across an edit would force a full copy on compact steps.
    pub fn snapshot_before_step(&self) -> Option<&Document> {
        match &self.undo.last()?.other {
            HistoryState::Snapshot(doc) if self.at_recorded_step() => Some(doc),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Affine, Rect};

    fn drawing() -> (Engine, Vec<ShapeId>) {
        let mut doc = Document::default();
        let ids = (0..5).map(|_| doc.ids_mut().shape()).collect::<Vec<_>>();
        for &id in &ids {
            doc.pages[0].layers[0].shapes.push(Shape::new(id, ShapeKind::Rect {
                rect: Rect::new(0., 0., 5., 5.), radius: 0., corners: None,
            }));
        }
        (Engine::new(doc), ids)
    }

    #[test]
    fn group_history_rechecks_indexed_layer_slots() {
        let (mut e, ids) = drawing();
        assert_eq!(e.document().find_shape(ids[4]).unwrap().id, ids[4]);
        e.run(&Command::Group { shapes: vec![ids[1], ids[4]] }).unwrap();
        assert!(e.document().locate(ids[4]).is_err());
        assert_eq!(e.document().find_shape(ids[4]).unwrap().id, ids[4]);
        e.undo().unwrap();
        assert_eq!(e.document().locate(ids[4]).unwrap().1, 4);
        e.redo().unwrap();
        assert!(e.document().shape(ids[4]).is_err());
        assert_eq!(e.document().find_shape(ids[4]).unwrap().id, ids[4]);
    }

    #[test]
    fn compact_group_restores_non_adjacent_slots_and_keeps_identities() {
        let (mut e, ids) = drawing();
        let shapes = |e: &Engine| e.document().pages[0].layers[0].shapes.as_ptr();
        let ptr = shapes(&e);
        let old = e.document().pages[0].layers[0].shapes.clone();
        let revision = e.revision();
        e.set_max_history_bytes(4096);
        e.begin_preview();
        e.run(&Command::Group { shapes: vec![ids[4], ids[1], ids[3]] }).unwrap();
        e.keep_preview();
        assert!(e.history_bytes() > 0 && e.history_bytes() < 4096);
        assert_eq!(e.compact_group_since(revision).unwrap().1, 1);
        let grouped = e.document().pages[0].layers[0].shapes.clone();
        let ShapeKind::Group { children } = &grouped[1].kind else { panic!() };
        assert_eq!(children.iter().map(|s| s.id).collect::<Vec<_>>(), [ids[1], ids[3], ids[4]]);
        assert!(grouped[1].uid.is_some());
        assert_eq!(e.undo().unwrap(), "Group");
        assert_eq!(e.document().pages[0].layers[0].shapes, old);
        assert!(e.new_shape_id() > grouped[1].id);
        e.redo().unwrap();
        assert_eq!(e.document().pages[0].layers[0].shapes, grouped);
        assert_eq!(shapes(&e), ptr);
        let render = e.shared_document();
        e.undo().unwrap();
        assert_eq!(render.pages[0].layers[0].shapes, grouped);
        assert_eq!(e.document().pages[0].layers[0].shapes, old);
    }

    #[test]
    fn mixed_history_expands_groups_on_both_sides_of_a_move() {
        let (mut e, ids) = drawing();
        let old = e.document().pages[0].layers[0].shapes.clone();
        let mark = e.begin_group();
        let shift = |id| Command::TransformShapes {
            shapes: vec![id], transform: Affine::translate((1., 2.)),
        };
        e.run(&shift(ids[0])).unwrap();
        e.run(&Command::Group { shapes: vec![ids[0], ids[2]] }).unwrap();
        e.run(&shift(e.document().pages[0].layers[0].shapes[0].id)).unwrap();
        e.run(&Command::SetTitle { title: "mixed".into() }).unwrap();
        e.end_group(mark, "Mixed");
        e.undo().unwrap();
        assert_eq!(e.document().pages[0].layers[0].shapes, old);
        e.run(&Command::Group { shapes: vec![ids[0], ids[2]] }).unwrap();
        e.amend(&Command::SetTitle { title: "amended".into() }).unwrap();
        e.undo().unwrap();
        assert_eq!(e.document().pages[0].layers[0].shapes, old);
    }

    #[test]
    fn group_rejects_invalid_members_and_falls_back_for_modified_children() {
        let (mut e, ids) = drawing();
        let old = e.document().pages[0].layers[0].shapes.clone();
        let rev = e.revision();
        assert!(e.run(&Command::Group { shapes: vec![ids[0], ShapeId(999)] }).is_err());
        assert_eq!(e.revision(), rev);
        let layer = e.document().pages[0].layers[0].id;
        let id = ShapeId(e.ids().peek_next());
        let mut changed = old[0].clone();
        changed.opacity = 0.25;
        let shape = group(id, vec![changed.clone(), old[1].clone()]);
        e.run_batch("Batch", &[
            Command::DeleteShapes { shapes: ids[..2].to_vec() },
            Command::AddShape { layer, shape },
            Command::Reorder { layer, shape: id, index: 0 },
        ]).unwrap();
        assert!(e.compact_group_since(rev).is_none());
        assert_eq!(e.document().find_shape(ids[0]), Some(&changed));
        e.undo().unwrap();
        assert_eq!(e.document().pages[0].layers[0].shapes, old);
    }
}
