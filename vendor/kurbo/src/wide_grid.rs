//! Optional spatial index over closed, axis-aligned bounds.
use crate::{CubicBatch, Rect};
use alloc::{borrow::Cow, boxed::Box, vec::Vec};

const ID_MASK: u32 = 0x00ff_ffff;
const GUARDS: u32 = 0x8080_8080;
const ONES: u32 = 0x0101_0101;
#[cfg(feature = "std")]
mod delta;
mod levels;

// Saturating conversion maps off-page coordinates to the boundary cells.
fn slot(x: f64, side: usize, scale: f64) -> usize {
    ((x * scale) as usize).min(side - 1)
}
fn span(r: Rect, side: usize, scale: f64) -> (usize, usize, usize, usize) {
    (
        slot(r.x0, side, scale),
        slot(r.y0, side, scale),
        slot(r.x1, side, scale),
        slot(r.y1, side, scale),
    )
}
fn keys((x, y, u, v): (usize, usize, usize, usize), side: usize) -> impl Iterator<Item = usize> {
    (y..=v).flat_map(move |row| (x..=u).map(move |col| row * side + col))
}
fn overlaps(r: Rect, q: Rect) -> bool {
    (r.x0 <= q.x1) & (r.y0 <= q.y1) & (r.x1 >= q.x0) & (r.y1 >= q.y0)
}

// Round both the nonnegative span and the subtraction outwards.
// Bit operations keep the library's Rust 1.85 minimum.
fn lower(x: f64, reach: f64) -> f64 {
    let above = f64::from_bits(reach.abs().to_bits() + 1);
    let z = x - above;
    if z == 0. {
        -f64::from_bits(1)
    } else if z == f64::NEG_INFINITY {
        z
    } else if z < 0. {
        f64::from_bits(z.to_bits() + 1)
    } else {
        f64::from_bits(z.to_bits() - 1)
    }
}
fn expanded(q: Rect, reach: [f64; 2]) -> Rect {
    Rect::new(lower(q.x0, reach[0]), lower(q.y0, reach[1]), q.x1, q.y1)
}
fn anchor(x: f64, y: f64, k: usize, side: usize) -> u32 {
    let a = (x - ((k % side) * 8) as f64) as u32;
    let b = (y - ((k / side) * 8) as f64) as u32;
    a.min(7) + 8 * b.min(7)
}

// Each byte contains a monotone seven-bit edge bin. Upper edges are
// reversed so a single guarded subtraction compares all four inequalities.
fn lanes(k: usize, side: usize, r: Rect, query: bool) -> u32 {
    let x = ((k % side) * 32) as f64;
    let y = ((k / side) * 32) as f64;
    let bin = |d: f64| ((d * 4.) as u32).min(127);
    let (a, b, c, d) = if query {
        (r.x1, r.y1, r.x0, r.y0)
    } else {
        (r.x0, r.y0, r.x1, r.y1)
    };
    bin(a - x) | (bin(b - y) << 8) | ((127 - bin(c - x)) << 16) | ((127 - bin(d - y)) << 24)
}
fn weight(r: Rect) -> u32 {
    let length = r.width().max(r.height());
    if length <= 2. {
        0
    } else if length <= 4. {
        1
    } else {
        3
    }
}
fn erase<T>(items: &mut Vec<T>, matches: impl Fn(&T) -> bool) {
    if let Some(i) = items.iter().position(matches) {
        items.swap_remove(i);
    }
}
struct Children {
    step: usize,
    lists: Vec<Vec<u32>>,
}
impl Children {
    fn key(&self, code: u32) -> usize {
        let pos = code as usize;
        pos / 8 / self.step * (8 / self.step) + (pos % 8) / self.step
    }
    fn push(&mut self, entry: u32) {
        let j = self.key(entry >> 24);
        self.lists[j].push(entry);
    }
}

#[derive(Default)]
struct Region {
    flat: Vec<u32>,
    children: Option<Box<Children>>,
    count: u32,
    score: u32,
    reach: [f64; 2],
}
impl Region {
    fn tune(&mut self) {
        let n = self.count;
        let w = self.score;
        let old = self.children.as_ref().map_or(0, |g| g.step);
        // Separate entry and exit thresholds avoid oscillation on edits.
        let flat = if old == 0 {
            n <= 256 || 2 * w >= 5 * n
        } else {
            n < 96 || 4 * w >= 11 * n
        };
        let (threshold, minimum, limit) = match old {
            0 => (6, 512, 2),
            1 => (7, 384, 3),
            4 => (4, 640, 1),
            _ => (7, 640, 1),
        };
        let step = if flat {
            0
        } else if 4 * w >= n * threshold {
            4
        } else if n >= minimum && 8 * w <= n * limit {
            1
        } else {
            2
        };
        if step == old {
            return;
        }
        if let Some(g) = self.children.take() {
            self.flat.reserve(n as usize);
            for ids in g.lists {
                self.flat.extend(ids);
            }
        }
        if step != 0 {
            let mut children = Children {
                step,
                lists: alloc::vec![Vec::new();(8/step)*(8/step)],
            };
            for id in core::mem::take(&mut self.flat) {
                children.push(id);
            }
            self.children = Some(Box::new(children));
        }
    }
}

/// An optional editable index for repeated bounding-box searches.
///
/// Short boxes have one anchor. Long boxes use coarse cells with packed
/// edge comparisons. A hierarchy limits replication to 16 cells per box.
/// Queries return the same input order and inclusive contacts as
/// [`CubicBatch::visible_indices`]. Reuse the output vector across queries.
///
/// ```
/// use kurbo::{Rect, WideGrid};
/// let bounds = [Rect::new(0., 0., 1., 1.), Rect::new(20., 0., 80., 2.)];
/// let mut grid = WideGrid::build(96, &bounds).unwrap();
/// let mut ids = Vec::new();
/// grid.query(Rect::new(1., 1., 20., 1.), &mut ids);
/// assert_eq!(ids, [0, 1]);
/// assert!(grid.replace(1, Rect::new(40., 0., 80., 2.)));
/// grid.query(Rect::new(1., 1., 20., 1.), &mut ids);
/// assert_eq!(ids, [0]);
/// ```
pub struct WideGrid<'a> {
    bounds: Cow<'a, [Rect]>,
    side: usize,
    regions: Vec<Region>,
    levels: levels::Levels,
    #[cfg(feature = "std")]
    delta: delta::Delta,
    hull: Rect,
    reach: [f64; 2],
}
impl CubicBatch {
    /// Borrow the measured bounds for an optional [`WideGrid`].
    /// See [`WideGrid::build`] for the width hint and input limits.
    pub fn wide_grid(&self, width: usize) -> Option<WideGrid<'_>> {
        WideGrid::build(width, self.bounds())
    }
}
impl<'a> WideGrid<'a> {
    /// Index finite, ordered rectangles. Returns `None` for invalid bounds
    /// or more than 2^24 entries. Width hints at the side of a square
    /// starting at (0, 0), clamped to 1..=4096 to bound grid metadata.
    /// Outside coordinates remain searchable in the edge cells.
    pub fn build(width: usize, bounds: &'a [Rect]) -> Option<Self> {
        Self::from_bounds(width, Cow::Borrowed(bounds))
    }
    /// Take ownership to avoid copying borrowed bounds on the first edit.
    pub fn from_vec(width: usize, bounds: Vec<Rect>) -> Option<WideGrid<'static>> {
        WideGrid::from_bounds(width, Cow::Owned(bounds))
    }
    fn from_bounds(width: usize, bounds: Cow<'a, [Rect]>) -> Option<Self> {
        if bounds.len() > 1 << 24 {
            return None;
        }
        let side = width.clamp(1, 4096).div_ceil(8);
        let hull = bounds.first().copied().unwrap_or(Rect::ZERO);
        let mut result = Self {
            bounds,
            side,
            regions: (0..side * side).map(|_| Region::default()).collect(),
            levels: levels::Levels::new(width),
            #[cfg(feature = "std")]
            delta: delta::Delta::default(),
            hull,
            reach: [0.; 2],
        };
        for i in 0..result.bounds.len() {
            let r = *result.bounds.get(i)?;
            if !valid(r) {
                return None;
            }
            result.change(i as u32, r, true);
        }
        for reg in &mut result.regions {
            if reg.count > 256 {
                reg.tune();
            }
        }
        Some(result)
    }
    /// All current boxes in ID order. After sparse edits to borrowed data,
    /// requesting this contiguous slice materializes and caches a full copy.
    pub fn bounds(&self) -> &[Rect] {
        #[cfg(feature = "std")]
        {
            self.delta.contiguous(&self.bounds)
        }
        #[cfg(not(feature = "std"))]
        {
            &self.bounds
        }
    }

    /// Read one current box without materializing the other bounds.
    pub fn bound(&self, id: usize) -> Option<Rect> {
        (id < self.bounds.len()).then(|| self.current(id))
    }

    #[inline]
    fn current(&self, id: usize) -> Rect {
        #[cfg(feature = "std")]
        {
            self.delta.get(&self.bounds, id)
        }
        #[cfg(not(feature = "std"))]
        {
            self.bounds[id]
        }
    }

    fn store(&mut self, id: usize, r: Rect) {
        #[cfg(feature = "std")]
        if let Cow::Borrowed(base) = &self.bounds {
            if let Some(owned) = self.delta.take() {
                self.bounds = Cow::Owned(owned);
            } else {
                if let Some(owned) = self.delta.set(base, id, r) {
                    self.bounds = Cow::Owned(owned);
                }
                return;
            }
        }
        self.bounds.to_mut()[id] = r;
    }

    /// Update a box, leaving the source batch unchanged. Invalid input
    /// returns false. With std, borrowed grids buffer sparse edits until
    /// bounds are requested or the edit set becomes dense. Without std,
    /// borrowed grids copy their bounds on the first change.
    pub fn replace(&mut self, id: usize, r: Rect) -> bool {
        if id >= self.bounds.len() || !valid(r) {
            return false;
        }
        let mut touched = [None; 2];
        self.apply(id, r, &mut touched);
        let [prev, next] = touched;
        if let Some(k) = prev.filter(|_| prev != next) {
            self.regions[k].tune();
        }
        if let Some(k) = next {
            self.regions[k].tune();
        }
        true
    }

    /// Apply edits in order and retune each affected parent once.
    /// The last edit wins for repeated IDs. An invalid ID or rectangle
    /// rejects the entire batch before changing the index.
    pub fn replace_many(&mut self, edits: &[(usize, Rect)]) -> bool {
        if edits
            .iter()
            .any(|&(id, r)| id >= self.bounds.len() || !valid(r))
        {
            return false;
        }
        let mut parents = Vec::new();
        for &(id, r) in edits {
            let mut touched = [None; 2];
            self.apply(id, r, &mut touched);
            parents.extend(touched.into_iter().flatten());
        }
        parents.sort_unstable();
        parents.dedup();
        for k in parents {
            self.regions[k].tune();
        }
        true
    }

    fn apply(&mut self, id: usize, r: Rect, touched: &mut [Option<usize>; 2]) {
        let old = self.current(id);
        if old == r {
            return;
        }
        self.store(id, r);
        touched[0] = self.change(id as u32, old, false);
        touched[1] = self.change(id as u32, r, true);
    }
    fn change(&mut self, id: u32, r: Rect, add: bool) -> Option<usize> {
        if add {
            self.hull = self.hull.union(r);
        }
        if r.width().max(r.height()) > 8. {
            self.levels.change(id, r, add);
            return None;
        }
        let k = slot(r.y0, self.side, 0.125) * self.side + slot(r.x0, self.side, 0.125);
        let code = anchor(r.x0, r.y0, k, self.side);
        let entry = id | (code << 24);
        let reg = &mut self.regions[k];
        if add {
            reg.count += 1;
            reg.score += weight(r);
            for (axis, len) in [r.width(), r.height()].into_iter().enumerate() {
                self.reach[axis] = self.reach[axis].max(len);
                reg.reach[axis] = reg.reach[axis].max(len);
            }
            if let Some(g) = &mut reg.children {
                g.push(entry);
            } else {
                reg.flat.push(entry);
            }
        } else {
            reg.count -= 1;
            reg.score -= weight(r);
            if let Some(g) = &mut reg.children {
                let j = g.key(code);
                erase(&mut g.lists[j], |&i| i == entry);
            } else {
                erase(&mut reg.flat, |&i| i == entry);
            }
            if reg.count == 0 {
                reg.reach = [0.; 2];
            }
        }
        Some(k)
    }

    /// Replace `out` with sorted unique IDs. Inverted windows are normalized.
    /// Non-finite windows disable culling, as in [`CubicBatch`].
    pub fn query(&self, viewport: Rect, out: &mut Vec<usize>) {
        out.clear();
        if !viewport.is_finite() {
            out.extend(0..self.bounds.len());
            return;
        }
        let q = viewport.abs();
        // The hull only grows on edits. A stale hull can miss a shortcut,
        // but cannot suppress a candidate.
        if !overlaps(self.hull, q) {
            return;
        }
        if q.contains_rect(self.hull) {
            out.extend(0..self.bounds.len());
            return;
        }
        let hit = |id: usize| overlaps(self.current(id), q);
        self.levels.query(q, |id| self.current(id), out);
        for k in keys(span(expanded(q, self.reach), self.side, 0.125), self.side) {
            let reg = &self.regions[k];
            if reg.count == 0 {
                continue;
            }
            let area = expanded(q, reg.reach);
            let x = k % self.side + 1;
            let y = k / self.side + 1;
            if (x < self.side && area.x0 >= (x * 8) as f64)
                || (y < self.side && area.y0 >= (y * 8) as f64)
            {
                continue;
            }
            let lo = anchor(area.x0, area.y0, k, self.side);
            let hi = anchor(area.x1, area.y1, k, self.side);
            let mut check = |entry: u32| {
                let id = (entry & ID_MASK) as usize;
                if hit(id) {
                    out.push(id);
                }
            };
            if let Some(g) = &reg.children {
                let n = 8 / g.step;
                let a = g.key(lo);
                let b = g.key(hi);
                for j in keys((a % n, a / n, b % n, b / n), n) {
                    for &entry in &g.lists[j] {
                        check(entry);
                    }
                }
            } else {
                let cols = (255u64 << (lo % 8)) & (255u64 >> (7 - hi % 8));
                let mask = (cols * 0x0101_0101_0101_0101)
                    & (u64::MAX << (lo & 56))
                    & (u64::MAX >> (56 - (hi & 56)));
                for &entry in &reg.flat {
                    if mask & (1u64 << (entry >> 24)) != 0 {
                        check(entry);
                    }
                }
            }
        }
        order_ids(out, self.bounds.len());
    }
}
// Owners already guarantee uniqueness. For dense output enumerate set
// bits in input order instead of comparison sorting all candidates.
fn order_ids(out: &mut Vec<usize>, n: usize) {
    if out.len() < 2048 || out.len() < n / 32 {
        out.sort_unstable();
        return;
    }
    let mut bits = alloc::vec![0u64;n.div_ceil(64)];
    for id in out.drain(..) {
        bits[id / 64] |= 1u64 << (id % 64);
    }
    for (block, mut word) in bits.into_iter().enumerate() {
        while word != 0 {
            out.push(block * 64 + word.trailing_zeros() as usize);
            word &= word - 1;
        }
    }
}
fn valid(r: Rect) -> bool {
    r.is_finite() && r.x0 <= r.x1 && r.y0 <= r.y1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CubicBez;
    use alloc::vec;

    fn verify(g: &WideGrid<'_>, q: Rect) {
        let mut got = vec![usize::MAX];
        g.query(q, &mut got);
        let expected: Vec<_> = g
            .bounds()
            .iter()
            .enumerate()
            .filter(|(_, r)| !q.is_finite() || overlaps(**r, q.abs()))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(got, expected, "{q:?}");
    }

    #[test]
    #[cfg(feature = "std")]
    fn sparse_edits_snapshot_and_promotion() {
        let b = vec![Rect::ZERO; 4096];
        let mut g = WideGrid::build(256, &b).unwrap();
        let a = Rect::new(1., 2., 3., 4.);
        let z = Rect::new(100., 100., 800., 800.);
        let mut ids = Vec::new();
        assert!(g.replace_many(&[(5, a), (1, z), (5, z), (1, Rect::ZERO)]));
        g.query(z, &mut ids);
        assert_eq!(ids, [5]);
        assert_eq!(g.bound(5), Some(z));
        assert_eq!(g.bound(4096), None);
        assert_eq!(g.delta.state(), (1, false));
        assert_eq!(g.bounds()[5], z);
        let ptr = g.bounds().as_ptr();
        assert_eq!(g.delta.state(), (1, true));
        assert!(g.replace(6, a));
        assert_eq!(ptr, g.bounds().as_ptr());
        assert_eq!(g.delta.state(), (0, false));
        assert_eq!(g.bounds()[5], z);
        assert_eq!(b[5], Rect::ZERO);
        let mut g = WideGrid::build(256, &b).unwrap();
        let edits: Vec<_> = (0..600).map(|i| (i, a)).collect();
        assert!(g.replace_many(&edits));
        assert!(matches!(g.bounds, Cow::Owned(_)));
        assert_eq!(g.delta.state(), (0, false));
        verify(&g, a);
    }

    #[test]
    fn atomic_batches_order_dense_and_sparse_outputs() {
        let mut b = vec![Rect::new(1., 1., 3., 4.); 8193];
        let mut g = WideGrid::from_vec(2048, b.clone()).unwrap();
        let wide = Rect::new(-40., -40., 1800., 1800.);
        assert!(!g.replace_many(&[(5, wide), (b.len(), wide)]));
        assert!(!g.replace_many(&[(6, wide), (2, Rect::new(1., 1., 0., 0.))]));
        assert_eq!(g.bounds(), b);
        let edits: Vec<_> = (0..b.len()).step_by(2).rev().map(|i| (i, wide)).collect();
        assert!(g.replace_many(&edits));
        for (i, r) in edits {
            b[i] = r;
        }
        let mut out = Vec::new();
        for q in [
            Rect::ZERO,
            wide,
            Rect::new(0., 0., 2., 2.),
            Rect::new(1900., 1900., 2000., 2000.),
        ] {
            g.query(q, &mut out);
            assert!(
                out.iter().copied().eq(b
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| overlaps(**r, q))
                    .map(|(i, _)| i))
            );
        }
        assert!(g.replace_many(&[]));
        assert_eq!(g.bounds(), b);
    }

    #[test]
    fn batch_order_inverted_windows_and_copy_on_write() {
        let curves: Vec<_> = (0..1537)
            .map(|i| {
                let x = ((i * 43) % 251) as f64 - 20.;
                let y = ((i * 17) % 137) as f64;
                let w = if i % 5 == 0 { 128. } else { 1. };
                CubicBez::new((x, y), (x, y + 3.), (x + w, y - 2.), (x + w, y + 1.))
            })
            .collect();
        let batch = CubicBatch::new(&curves).unwrap();
        let mut g = batch.wide_grid(192).unwrap();
        assert!(matches!(g.bounds, Cow::Borrowed(_)));
        let mut ids = Vec::new();
        for i in -40..320 {
            let x = f64::from(i);
            for q in [
                Rect::new(x, 65., x + 0.5, 65.5),
                Rect::new(x, 137., x - 64., -1.),
                Rect::new(x, 0., x, 0.),
            ] {
                g.query(q, &mut ids);
                assert!(ids.iter().copied().eq(batch.visible_indices(q)));
            }
        }
        verify(&g, Rect::new(f64::NAN, 0., 1., 1.));
        let old = batch.bounds()[0];
        assert!(!g.replace(curves.len(), old));
        assert!(!g.replace(0, Rect::new(0., 0., f64::INFINITY, 1.)));
        assert!(matches!(g.bounds, Cow::Borrowed(_)));
        assert!(g.replace(0, Rect::ZERO));
        assert_eq!(batch.bounds()[0], old);
        assert_eq!(g.bounds()[0], Rect::ZERO);
        verify(&g, Rect::ZERO);
    }

    #[test]
    fn transitions_and_large_spans() {
        let short = Rect::new(1., 1., 2., 2.);
        let mut g = WideGrid::from_vec(512, vec![short; 700]).unwrap();
        assert!(g.regions[0].children.is_some());
        for r in [
            Rect::new(1., 1., 9., 9.),
            Rect::new(-300., -300., 900., 900.),
            Rect::new(30., 32., 160., 48.),
            short,
        ] {
            for id in 0..700 {
                assert!(g.replace(id, r));
                if id % 19 == 0 {
                    for q in [
                        short,
                        Rect::new(9., 9., 9., 9.),
                        Rect::new(512., 512., 512., 512.),
                        Rect::new(-10., -10., 40., 40.),
                    ] {
                        verify(&g, q);
                    }
                }
            }
            assert_eq!(g.regions[0].children.is_some(), r == short);
            let refs = g.levels.references();
            if r.width() > 8. {
                assert!((700..=700 * 16).contains(&refs));
            } else {
                assert_eq!(refs, 0);
            }
        }
    }

    #[test]
    fn quantized_boundaries_and_saturation() {
        let mut b = Vec::new();
        let mut qs = Vec::new();
        for i in -10..=280 {
            let x = f64::from(i) * 0.25;
            for y in [x, lower(x, 0.), -lower(-x, 0.)] {
                b.push(Rect::new(y - 33., y, y, y + 13.));
                b.push(Rect::new(y, y - 12., y + 64., y));
                b.push(Rect::new(y - 0.1, y, y, y + 0.2));
                qs.push(Rect::new(y, y, y, y));
            }
        }
        b.push(Rect::new(-f64::MAX, 0., f64::MAX, 1.));
        for width in [0, 63, 97] {
            let g = WideGrid::build(width, &b).unwrap();
            for &q in &qs {
                verify(&g, q);
            }
        }
    }

    #[test]
    fn empty_invalid_and_partial_cells() {
        assert!(WideGrid::build(0, &[Rect::new(1., 0., 0., 1.)]).is_none());
        assert!(WideGrid::build(0, &[Rect::new(f64::NAN, 0., 1., 1.)]).is_none());
        verify(&WideGrid::build(0, &[]).unwrap(), Rect::ZERO);
        let mut seed = 701u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 32) % 16000) as f64 / 100. - 30.
        };
        let mut b: Vec<_> = (0..4000)
            .map(|i| {
                let (x, y) = (next(), next());
                let w = [0.5, 1., 3., 8., 8.01, 128.][i % 6];
                Rect::new(x, y, x + w, y + w * 0.5)
            })
            .collect();
        let mut g = WideGrid::from_vec(99, b.clone()).unwrap();
        for i in 0..64000 {
            let j = (i * 73) % b.len();
            let (x, y) = (next(), next());
            let w = if i % 7 == 0 { 128. } else { (i % 9) as f64 };
            b[j] = Rect::new(x, y, x + w, y + 1.);
            assert!(g.replace(j, b[j]));
            if i % 257 == 0 {
                assert_eq!(g.bounds(), b);
                verify(&g, Rect::new(x, y, x + 0.5, y + 0.5));
                verify(&g, Rect::new(y, x, y + 4., x + 4.));
            }
        }
    }
}
