//! Batched cubic geometry and conservative viewport queries.
use crate::{CubicBez, MAX_EXTREMA, ParamCurve, Rect};
use alloc::vec::Vec;
use arrayvec::ArrayVec;

/// Measurements in input order, independent of later changes to the curves.
/// Rebuild after editing geometry. Changing the viewport needs no rebuild.
///
/// ```
/// use kurbo::{CubicBatch, CubicBez, Rect};
/// let c = CubicBez::new((0., 0.), (1., 2.), (2., -2.), (3., 0.));
/// let batch = CubicBatch::with_lengths(&[c], 1e-6).unwrap();
/// let view = Rect::new(0., 0., 1., 1.);
/// assert_eq!(batch.visibility_masks(view).next(), Some(1));
/// assert_eq!(batch.visible_indices(view).next(), Some(0));
/// ```
#[derive(Debug)]
pub struct CubicBatch {
    bounds: Vec<Rect>,
    extrema: Vec<ArrayVec<f64, MAX_EXTREMA>>,
    lengths: Option<Vec<f64>>,
    groups: Vec<Rect>,
    edge_masks: Option<EdgeMasks>,
}

// For spatially scattered input, group envelopes often cover most of the
// page. Store cumulative edge masks in band-major order so a query reads
// only the relevant rows. Equal bins always get an exact f64 test.
const BINS: usize = 32;
#[derive(Debug)]
struct EdgeMasks {
    page: Rect,
    rows: Vec<u64>,
    stride: usize,
}

impl EdgeMasks {
    fn bins(page: Rect, r: Rect) -> [usize; 4] {
        let slot = |v: f64, lo: f64, hi: f64| {
            (((v - lo) / (hi - lo) * BINS as f64) as usize).min(BINS - 1)
        };
        [
            slot(r.x0, page.x0, page.x1),
            slot(r.y0, page.y0, page.y1),
            slot(r.x1, page.x0, page.x1),
            slot(r.y1, page.y0, page.y1),
        ]
    }

    fn build(groups: &[Rect], bounds: &[Rect]) -> Option<Self> {
        let stride = groups.len();
        if stride < 16 {
            return None;
        }
        let page = groups.iter().copied().reduce(|a, b| a.union(b))?;
        if !page.width().is_normal() || !page.height().is_normal() {
            return None;
        }
        let scattered = groups
            .iter()
            .filter(|r| r.width() > page.width() * 0.5 && r.height() > page.height() * 0.5)
            .count();
        if scattered < stride.div_ceil(2) {
            return None;
        }
        let mut rows = alloc::vec![0u64; 4 * (BINS + 1) * stride];
        for (i, &r) in bounds.iter().enumerate() {
            for (axis, b) in Self::bins(page, r).into_iter().enumerate() {
                let slot = (axis * (BINS + 1) + b + 1) * stride + i / 64;
                *rows.get_mut(slot)? |= 1u64 << (i % 64);
            }
        }
        // Row k stores exactly the edges with a bin strictly below k.
        for plane in rows.chunks_exact_mut((BINS + 1) * stride) {
            for row in 1..=BINS {
                let (before, after) = plane.split_at_mut(row * stride);
                for (word, &prev) in after.iter_mut().zip(before.iter().skip((row - 1) * stride)) {
                    *word |= prev;
                }
            }
        }
        Some(Self { page, rows, stride })
    }

    fn candidates(&self, block: usize, [left, top, right, bottom]: [usize; 4]) -> (u64, u64) {
        let row = |axis: usize, b: usize| {
            let offset = (axis * (BINS + 1) + b) * self.stride + block;
            self.rows.get(offset).copied().unwrap_or_default()
        };
        let outer = row(0, right + 1) & row(1, bottom + 1) & !row(2, left) & !row(3, top);
        let inner = row(0, right) & row(1, bottom) & !row(2, left + 1) & !row(3, top + 1);
        (inner, outer & !inner)
    }
}

impl CubicBatch {
    /// Compute extrema and bounds without integrating lengths.
    /// Returns None for non-finite geometry, unsafe derivative ranges or non-finite results.
    pub fn new(curves: &[CubicBez]) -> Option<Self> {
        Self::build(curves, None)
    }

    /// Also compute the length of each curve with a positive finite absolute
    /// tolerance per curve. Invalid tolerance or non-finite results return None.
    pub fn with_lengths(curves: &[CubicBez], accuracy: f64) -> Option<Self> {
        if !accuracy.is_finite() || accuracy <= 0.0 {
            return None;
        }
        Self::build(curves, Some(accuracy))
    }

    fn build(curves: &[CubicBez], accuracy: Option<f64>) -> Option<Self> {
        let mut bounds = Vec::with_capacity(curves.len());
        let mut extrema = Vec::with_capacity(curves.len());
        let mut lengths = accuracy.map(|_| Vec::with_capacity(curves.len()));
        let mut groups = Vec::with_capacity(curves.len().div_ceil(64));
        for group in curves.chunks(64) {
            let mut hull: Option<Rect> = None;
            for c in group {
                if !c.is_finite() {
                    return None;
                }
                let edges = c.edge_vectors();
                // Leave headroom for the coordinate derivative coefficients.
                if !edges
                    .iter()
                    .all(|v| v.x.abs() <= f64::MAX / 4.0 && v.y.abs() <= f64::MAX / 4.0)
                {
                    return None;
                }
                let roots = CubicBez::extrema_from_edges(edges);
                let mut rect = Rect::from_points(c.p0, c.p3);
                for &t in &roots {
                    let point = c.eval(t);
                    if !point.is_finite() {
                        return None;
                    }
                    rect = rect.union_pt(point);
                }
                if let (Some(tol), Some(out)) = (accuracy, &mut lengths) {
                    let length = c.length_from_edges(tol, edges);
                    if !length.is_finite() {
                        return None;
                    }
                    out.push(length);
                }
                hull = Some(hull.map_or(rect, |r| r.union(rect)));
                bounds.push(rect);
                extrema.push(roots);
            }
            groups.push(hull?);
        }
        Some(Self {
            edge_masks: EdgeMasks::build(&groups, &bounds),
            bounds,
            extrema,
            lengths,
            groups,
        })
    }

    /// Geometric bounds, excluding stroke and effects.
    pub fn bounds(&self) -> &[Rect] {
        &self.bounds
    }

    /// Sorted interior parameter values for each curve's coordinate extrema.
    pub fn extrema(&self) -> &[ArrayVec<f64, MAX_EXTREMA>] {
        &self.extrema
    }

    /// Per-curve lengths if constructed with [`Self::with_lengths`].
    pub fn lengths(&self) -> Option<&[f64]> {
        self.lengths.as_deref()
    }

    /// One mask per group of 64 consecutive curves. Low bits come first.
    /// Edge contact counts. Unused tail bits are zero. A non-finite viewport
    /// disables culling. Expand the viewport for strokes and effects.
    pub fn visibility_masks(&self, viewport: Rect) -> impl Iterator<Item = u64> + '_ {
        let valid = viewport.is_finite();
        let view = viewport.abs();
        let overlaps = move |r: Rect| {
            (r.x0 <= view.x1) & (r.x1 >= view.x0) & (r.y0 <= view.y1) & (r.y1 >= view.y0)
        };
        let index = self
            .edge_masks
            .as_ref()
            .map(|e| (e, EdgeMasks::bins(e.page, view)));
        self.groups
            .iter()
            .zip(self.bounds.chunks(64))
            .enumerate()
            .map(move |(block, (&group, chunk))| {
                if !valid || view.contains_rect(group) {
                    return u64::MAX >> (64 - chunk.len());
                }
                if !overlaps(group) {
                    return 0;
                }
                if let Some((edges, bins)) = index {
                    let (mut accepted, mut pending) = edges.candidates(block, bins);
                    while pending != 0 {
                        let i = pending.trailing_zeros() as usize;
                        if chunk.get(i).is_some_and(|&r| overlaps(r)) {
                            accepted |= 1u64 << i;
                        }
                        pending &= pending - 1;
                    }
                    return accepted;
                }
                chunk
                    .iter()
                    .enumerate()
                    .fold(0, |bits, (i, &r)| bits | (u64::from(overlaps(r)) << i))
            })
    }

    /// Iterate bounding-box candidates in input order without allocation.
    pub fn visible_indices(&self, viewport: Rect) -> impl Iterator<Item = usize> + '_ {
        self.visibility_masks(viewport)
            .enumerate()
            .flat_map(|(block, mut mask)| {
                core::iter::from_fn(move || {
                    if mask == 0 {
                        return None;
                    }
                    let index = block * 64 + mask.trailing_zeros() as usize;
                    mask &= mask - 1;
                    Some(index)
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ParamCurveArclen, ParamCurveExtrema};

    fn curve(i: usize) -> CubicBez {
        let x = (i % 37) as f64;
        let y = (i / 37) as f64;
        CubicBez::new((x, y), (x - 3., y + 2.), (x + 2., y - 4.), (x + 1., y))
    }

    #[test]
    fn measurements_match_independent_queries() {
        let mut curves: Vec<_> = (0..257).map(curve).collect();
        curves.extend([
            CubicBez::new((0., 0.), (0., 0.), (0., 0.), (0., 0.)),
            CubicBez::new((0., 0.), (1., 0.), (-1., 0.), (1., 0.)),
            CubicBez::new((0., 0.), (1., 1.), (-1., 1.), (0., 0.)),
        ]);
        let geometry = CubicBatch::new(&curves).unwrap();
        assert!(geometry.lengths().is_none());
        let batch = CubicBatch::with_lengths(&curves, 1e-7).unwrap();
        assert_eq!(batch.bounds(), geometry.bounds());
        assert_eq!(batch.extrema(), geometry.extrema());
        for (i, c) in curves.iter().enumerate() {
            assert_eq!(batch.bounds()[i], ParamCurveExtrema::bounding_box(c));
            assert_eq!(batch.extrema()[i], c.extrema());
            assert_eq!(batch.lengths().unwrap()[i], c.arclen(1e-7));
        }
    }

    #[test]
    fn mask_order_touching_edges_and_tail() {
        for n in [0, 1, 63, 64, 65, 127, 128, 129, 2049] {
            let curves: Vec<_> = (0..n).map(curve).collect();
            let batch = CubicBatch::new(&curves).unwrap();
            for view in [
                Rect::new(-20., -20., 100., 100.),
                Rect::new(8., 8., 2., 2.),
                Rect::ZERO,
                Rect::new(-10., 0., -9., 1.),
                Rect::new(3., 0., 3., 60.),
            ] {
                let v = view.abs();
                let expected: Vec<_> = batch
                    .bounds()
                    .iter()
                    .enumerate()
                    .filter_map(|(i, r)| {
                        (!(r.x1 < v.x0 || r.x0 > v.x1 || r.y1 < v.y0 || r.y0 > v.y1)).then_some(i)
                    })
                    .collect();
                assert_eq!(batch.visible_indices(view).collect::<Vec<_>>(), expected);
                assert_eq!(batch.visibility_masks(view).count(), n.div_ceil(64));
            }
        }
        let point = CubicBez::new((1., 2.), (1., 2.), (1., 2.), (1., 2.));
        let batch = CubicBatch::new(&[point; 65]).unwrap();
        for v in [Rect::new(0., 0., 1., 2.), Rect::new(f64::NAN, 0., 0., 1.)] {
            assert_eq!(batch.visibility_masks(v).collect::<Vec<_>>(), [u64::MAX, 1]);
        }
    }

    #[test]
    fn scattered_masks_match_scan_on_bin_boundaries() {
        let curves: Vec<_> = (0..2051)
            .map(|i| {
                let x = f64::from((i * 73) % 257);
                let y = f64::from((i * 113) % 257);
                CubicBez::new((x, y), (x, y), (x, y), (x, y))
            })
            .collect();
        let batch = CubicBatch::new(&curves).unwrap();
        assert!(batch.edge_masks.is_some());
        for i in -2..=258 {
            let x = f64::from(i);
            for w in [0., 0.001, 32., 201.] {
                let v = Rect::new(x, 256. - x, x + w, 256. - x + w);
                let expected = batch
                    .bounds()
                    .iter()
                    .enumerate()
                    .filter_map(|(j, &r)| v.contains_rect(r).then_some(j));
                assert!(expected.eq(batch.visible_indices(v)));
            }
        }
    }

    #[test]
    fn invalid_input() {
        for tol in [0., -1., f64::NAN, f64::INFINITY] {
            assert!(CubicBatch::with_lengths(&[curve(0)], tol).is_none());
        }
        let mut c = curve(0);
        c.p2.x = f64::NAN;
        assert!(CubicBatch::new(&[c]).is_none());
        c.p2.x = f64::MAX;
        assert!(CubicBatch::new(&[c]).is_none());
    }
}
