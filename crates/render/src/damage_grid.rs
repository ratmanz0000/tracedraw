//! Reuse only numeric damage bounds across successive underlay snapshots.
//! Every query still resolves positions against the current paint layers.
use super::*;
use std::sync::{Arc, Mutex, Weak};
use tracedraw_core::geometry::{GridSpace, WideGrid};

/// A previous underlay can lend its numeric index without retaining a document.
#[derive(Clone, Default)]
pub struct DamageGrid(Arc<Mutex<Option<Entry>>>);

struct Entry {
    document: Weak<Document>,
    page: PageId,
    index: Option<PanIndex>,
}

impl Entry {
    fn matches(&self, p: &ProgressivePage) -> bool {
        // The weak reference prevents address reuse while this entry exists.
        self.page == p.page && self.document.as_ptr() == Arc::as_ptr(&p.document)
    }
}

impl ProgressivePage {
    /// Obtain the index handle without waiting for a render worker.
    pub fn damage_grid(&self) -> Option<DamageGrid> {
        self.damage_grid.get().cloned()
    }

    /// Offer storage after a verified translation. The next damage request
    /// checks the current page bounds before any candidates can be reused.
    pub fn reuse_damage_grid(&self, previous: DamageGrid) {
        let _ = self.damage_grid.set(previous);
    }

    pub(super) fn with_damage_index<T>(&self, f: impl FnOnce(Option<&PanIndex>) -> T) -> T {
        if let Some(index) = self.pan_index.get() {
            return f(Some(index));
        }
        let guard = self.damage_grid.get().and_then(|g| g.0.try_lock().ok());
        let entry = guard.as_deref().and_then(Option::as_ref);
        f(entry.filter(|e| e.matches(self)).and_then(|e| e.index.as_ref()))
    }

    pub(super) fn prepare_damage_grid(
        &self,
        layers: &[PaintLayer<'_>],
        boxes: &PageBounds,
        view: Rect,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) {
        // Small pages and pages dominated by effects have no sparse effect
        // list. A full view is cheaper to scan than to index and enumerate.
        let (Some(effects), Some(extent)) = (&boxes.effect_positions, boxes.indexed_extent) else {
            return;
        };
        if self.pan_index.get().is_some() || !view.is_finite() || view.contains_rect(extent)
            || is_cancelled(cancel)
        {
            return;
        }
        let grid = self.damage_grid.get_or_init(DamageGrid::default);
        let Ok(mut slot) = grid.0.try_lock() else { return };
        if slot.as_ref().is_some_and(|e| e.matches(self)) {
            return;
        }
        let previous = slot.take().and_then(|e| e.index);
        let index = refresh(previous, layers, boxes, effects, extent, cancel);
        if !is_cancelled(cancel) {
            *slot = Some(Entry {
                document: Arc::downgrade(&self.document),
                page: self.page,
                index,
            });
        }
    }
}

// Walk only the compact rows already measured for the page. Keep masks,
// casts, symbols and uncertain bounds on the original band_shapes path.
// The grid stores no object IDs, pointers, or device-space coordinates.
pub(super) fn refresh(
    previous: Option<PanIndex>,
    layers: &[PaintLayer<'_>],
    boxes: &PageBounds,
    effects: &[PaintPosition],
    extent: Rect,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<PanIndex> {
    let count = layers.iter().filter(|l| l.visible).map(|l| l.shapes.len()).sum::<usize>();
    // Bound the optional allocation and the uncancellable grid construction.
    if !(4096..=262_144).contains(&count) {
        return None;
    }
    let (old, space, mut positions, mut always) = match previous {
        Some(PanIndex { root: Some(PanTree::Grid { grid, space, positions }), always, .. }) => {
            (Some(grid), space, positions, always)
        }
        _ => (None, GridSpace::new(extent, count)?, Vec::with_capacity(count), Vec::new()),
    };
    positions.clear();
    always.clear();
    let mut bounds = if old.is_none() { Vec::with_capacity(count) } else { Vec::new() };
    let old_bounds = old.as_deref().map(WideGrid::bounds);
    let mut edits = Vec::new();
    let mut effects = effects.iter().copied().peekable();
    let mut seen = std::collections::HashSet::new();
    for (l, layer) in layers.iter().enumerate().filter(|(_, l)| l.visible) {
        let row = boxes.top.get(&layer.id)?;
        if !seen.insert(layer.id) || row.len() != layer.shapes.len() {
            return None;
        }
        for (i, &reach) in row.iter().enumerate() {
            if is_cancelled(cancel) {
                return None;
            }
            let pos = (l, i);
            if effects.next_if_eq(&pos).is_some() || reach.is_none() {
                always.push(pos);
                continue;
            }
            let rect = space.map(reach?);
            if let Some(prior) = old_bounds {
                let id = positions.len();
                if *prior.get(id)? != rect {
                    // A translation normally changes just one bound. A
                    // different layout should use the ordinary scan.
                    if edits.len() >= 32 {
                        return None;
                    }
                    edits.push((id, rect));
                }
            } else {
                bounds.push(rect);
            }
            positions.push(pos);
        }
    }
    if always.len() > count / 4 || is_cancelled(cancel) {
        return None;
    }
    let grid = if let Some(mut grid) = old {
        if grid.bounds().len() != positions.len() || !grid.replace_many(&edits) {
            return None;
        }
        grid
    } else {
        Box::new(WideGrid::from_vec(space.width, bounds)?)
    };
    Some(PanIndex {
        layer_words: paint_order::layer_words(layers.iter().map(|l| l.shapes.len())),
        root: Some(PanTree::Grid { grid, space, positions }),
        flat_shadows: None,
        all_flat_shadows: Vec::new(),
        always,
        guarded: Vec::new(),
    })
}
