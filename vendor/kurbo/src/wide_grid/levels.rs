//! Hierarchical coverage of boxes larger than an anchor cell.
use super::{GUARDS, ID_MASK, ONES, erase, keys, lanes, overlaps, slot};
use crate::Rect;
use alloc::vec::Vec;

const PREV_X: u32 = 1 << 24;
const PREV_Y: u32 = 1 << 25;
// Keep thin crossings in fine cells. Coarsen broad rectangles until
// the actual number of replicas is bounded, including edge contacts.
const REPLICAS: usize = 16;

struct Level {
    side: usize,
    rows: usize,
    scale: (f64, f64),
    cells: Vec<Vec<(u32, u32)>>,
    members: usize,
}

impl Level {
    fn scaled(&self, r: Rect) -> Rect {
        let (x, y) = self.scale;
        if x == 1. && y == 1. {
            r
        } else {
            Rect::new(r.x0 * x, r.y0 * y, r.x1 * x, r.y1 * y)
        }
    }
    fn range(&self, r: Rect) -> (usize, usize, usize, usize) {
        (
            slot(r.x0, self.side, 1. / 32.),
            slot(r.y0, self.rows, 1. / 32.),
            slot(r.x1, self.side, 1. / 32.),
            slot(r.y1, self.rows, 1. / 32.),
        )
    }
}

pub(super) struct Levels(Vec<Level>);

impl Levels {
    pub(super) fn new(width: usize) -> Self {
        let mut side = width.clamp(1, 4096).div_ceil(32);
        let mut factor = 1.;
        let mut levels = Vec::new();
        loop {
            levels.push(Level {
                side,
                rows: side,
                scale: (factor, factor),
                cells: Vec::new(),
                members: 0,
            });
            if side * side <= REPLICAS {
                break;
            }
            // For very elongated boxes use one strip along the long axis.
            // Keep the other axis at full resolution for small windows.
            if factor == 1. && side > 8 {
                let f = 1. / side.next_power_of_two() as f64;
                for (cols, rows, scale) in [(1, side, (f, 1.)), (side, 1, (1., f))] {
                    levels.push(Level {
                        side: cols,
                        rows,
                        scale,
                        cells: Vec::new(),
                        members: 0,
                    });
                }
            }
            side = side.div_ceil(2);
            factor *= 0.5;
        }
        Self(levels)
    }

    pub(super) fn change(&mut self, id: u32, r: Rect, add: bool) {
        for level in &mut self.0 {
            let side = level.side;
            let scaled = level.scaled(r);
            let range = level.range(scaled);
            let (x, y, u, v) = range;
            let limit = if level.rows == side { REPLICAS } else { 2 };
            if (u - x + 1) * (v - y + 1) > limit {
                continue;
            }
            if add {
                if level.cells.is_empty() {
                    level.cells.resize_with(side * level.rows, Vec::new);
                }
                level.members += 1;
            } else {
                level.members -= 1;
            }
            for k in keys(range, side) {
                let cell = &mut level.cells[k];
                if add {
                    let flags = if k % side > x { PREV_X } else { 0 }
                        | if k / side > y { PREV_Y } else { 0 };
                    cell.push((id | flags, lanes(k, side, scaled, false)));
                } else {
                    erase(cell, |&(i, _)| i & ID_MASK == id);
                }
            }
            return;
        }
    }

    pub(super) fn query(&self, q: Rect, bounds: impl Fn(usize) -> Rect, out: &mut Vec<usize>) {
        for level in &self.0 {
            if level.members == 0 {
                continue;
            }
            let side = level.side;
            let scaled = level.scaled(q);
            let range = level.range(scaled);
            for k in keys(range, side) {
                // The sole owner is max(object start, query start) per axis.
                // If both spans include a preceding cell, skip this replica.
                let skip = if k % side > range.0 { PREV_X } else { 0 }
                    | if k / side > range.1 { PREV_Y } else { 0 };
                let upper = lanes(k, side, scaled, true) | GUARDS;
                for &(tag, lower) in &level.cells[k] {
                    let d = upper - lower;
                    if (tag & skip == 0) & (d & GUARDS == GUARDS) {
                        let id = (tag & ID_MASK) as usize;
                        // Saturated edges and ties need the original coordinates.
                        if (d - ONES) & GUARDS == GUARDS || overlaps(bounds(id), q) {
                            out.push(id);
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn references(&self) -> usize {
        self.0
            .iter()
            .flat_map(|level| &level.cells)
            .map(Vec::len)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn thin_strips_use_at_most_two_cells_and_handle_ties() {
        for width in [1023, 2945, 4096] {
            let mut levels = Levels::new(width);
            let b = [
                Rect::new(-40., 31., 3800., 32.),
                Rect::new(63., -40., 64., 3800.),
            ];
            for (i, &r) in b.iter().enumerate() {
                levels.change(i as u32, r, true);
            }
            assert_eq!(levels.references(), 4);
            for x in [-41., -40., 0., 63., 64., 3799., 3800., 3801.] {
                for y in [-41., -40., 0., 31., 32., 3799., 3800., 3801.] {
                    let q = Rect::new(x, y, x, y);
                    let mut ids = Vec::new();
                    levels.query(q, |id| b[id], &mut ids);
                    ids.sort_unstable();
                    assert!(ids.into_iter().eq((0..2).filter(|&id| overlaps(b[id], q))));
                }
            }
        }
    }

    #[test]
    fn unique_before_sort_and_erase_across_levels() {
        let bounds = [
            Rect::new(-50., 32., 128., 48.),
            Rect::new(0., 0., 4096., 4096.),
            Rect::new(-f64::MAX, -1., f64::MAX, 1000.),
            Rect::new(512., 512., 1024., 1024.),
            Rect::new(4096., 4096., 9000., 8000.),
        ];
        for width in [31, 99, 4031, 4096] {
            let mut levels = Levels::new(width);
            for (id, &r) in bounds.iter().enumerate() {
                levels.change(id as u32, r, true);
            }
            assert!(levels.references() <= bounds.len() * REPLICAS);
            for x in [-200., 0., 32., 128., 512., 900., 4096., 4200.] {
                for y in [-1., 32., 48., 512., 1024., 4096.] {
                    for size in [0., 32., 1024., 8192.] {
                        let q = Rect::new(x, y, x + size, y + size);
                        let mut ids = Vec::new();
                        levels.query(q, |id| bounds[id], &mut ids);
                        ids.sort_unstable();
                        assert!(
                            ids.into_iter()
                                .eq((0..bounds.len()).filter(|&id| overlaps(bounds[id], q)))
                        );
                    }
                }
            }
            for (id, &r) in bounds.iter().enumerate() {
                levels.change(id as u32, r, false);
            }
            assert_eq!(levels.references(), 0);
        }
    }
}
