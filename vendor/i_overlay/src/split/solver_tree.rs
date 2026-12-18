use crate::core::edge_data::OverlayEdgeData;
use crate::core::integer::OverlayInt;
use crate::core::solver::Solver;
use crate::geom::line_range::LineRange;
use crate::geom::x_segment::XSegment;
use crate::segm::segment::Segment;
use crate::segm::winding::WindingCount;
use crate::split::snap_radius::SnapRadius;
use crate::split::solver::SplitSolver;
use alloc::vec::Vec;
use i_float::int::number::int::IntNumber;
use i_float::int::number::wide_int::WideIntNumber;
use i_tree::Expiration;
use i_tree::ExpiredVal;
use i_tree::seg::exp::{SegExpCollection, SegRange};
use i_tree::seg::tree::SegExpTree;

// Short intervals live once at their lower leaf. Longer intervals stay
// exclusively in the original interval tree, which every query visits.
#[derive(Default)]
struct Parent {
    occupied: u32,
    leaves: [Vec<usize>; 32],
}

struct FineTree<I: OverlayInt> {
    origin: I,
    shift: u32,
    parents: Vec<Parent>,
}

impl<I: OverlayInt> FineTree<I> {
    fn new<C: WindingCount, D: OverlayEdgeData<C>>(
        edges: &[Segment<C, I, D>],
        origin: I,
        top: I,
    ) -> Option<Self> {
        if edges.len() < 1024 || top <= origin {
            return None;
        }
        // Only pay for the second level when many X intervals stay active.
        let step = (edges.len() - 128) / 32;
        let busy = (0..32)
            .filter(|&k| {
                let i = k * step;
                edges[i].x_segment.b.x >= edges[i + 128].x_segment.a.x
            })
            .count();
        if busy < 4 {
            return None;
        }
        let shift = (top.to_wide() - origin.to_wide()).ilog2().saturating_sub(9);
        Some(Self {
            origin,
            shift,
            parents: (0..32).map(|_| Parent::default()).collect(),
        })
    }

    fn index(&self, y: I) -> usize {
        // Clamp defensively if a later snap pass changes the bounds.
        ((y.max(self.origin).to_wide() - self.origin.to_wide()) >> self.shift)
            .to_usize()
            .min(1023)
    }

    fn visit(&mut self, lo: usize, hi: usize, mut keep: impl FnMut(usize) -> bool) {
        // A previously inserted interval can extend one leaf above its start.
        let first = lo.saturating_sub(1);
        for p in (first >> 5)..=(hi >> 5) {
            let parent = &mut self.parents[p];
            let from = first.saturating_sub(p * 32);
            let to = (hi - p * 32).min(31);
            let mut bits = parent.occupied & (u32::MAX << from) & (u32::MAX >> (31 - to));
            while bits != 0 {
                let k = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let leaf = &mut parent.leaves[k];
                leaf.retain(|&id| keep(id));
                if leaf.is_empty() {
                    parent.occupied &= !(1 << k);
                }
            }
        }
    }

    fn insert(&mut self, lo: usize, id: usize) {
        let parent = &mut self.parents[lo >> 5];
        parent.occupied |= 1 << (lo & 31);
        parent.leaves[lo & 31].push(id);
    }
}

#[derive(Clone, Copy)]
struct IdSegment<I: IntNumber> {
    id: usize,
    x_segment: XSegment<I>,
}

impl<I: IntNumber + Expiration> ExpiredVal<I> for IdSegment<I> {
    #[inline]
    fn expiration(&self) -> I {
        self.x_segment.b.x
    }
}

impl<I> SplitSolver<I>
where
    I: OverlayInt,
{
    pub(super) fn tree_split<C: WindingCount, D: OverlayEdgeData<C>>(
        &mut self,
        snap_radius: SnapRadius,
        segments: &mut Vec<Segment<C, I, D>>,
        solver: &Solver,
        store: &mut D::Store,
    ) -> bool {
        let range: SegRange<I> = if let Some(range) = segments.ver_range() {
            range.into()
        } else {
            return false;
        };
        let mut tree: SegExpTree<I, I, IdSegment<I>> = if let Some(tree) = SegExpTree::new(range) {
            tree
        } else {
            return self.list_split(snap_radius, segments, solver, store);
        };

        let mut reusable_buffer = Vec::new();

        let mut need_to_fix = true;
        let mut any_intersection = false;

        let mut snap_radius = snap_radius;

        while need_to_fix && segments.len() > 2 {
            need_to_fix = false;
            self.marks.clear();

            let radius_squared = snap_radius.radius_squared::<I>();
            let mut fine = FineTree::new(segments, range.min, range.max);

            for (i, si) in segments.iter().enumerate() {
                let time = si.x_segment.a.x;
                let range = si.x_segment.y_range();
                let si_range = range.clone().into();
                let mut check = |sj: IdSegment<I>| {
                    #[cfg(feature = "audit_counts")]
                    crate::audit_counts::TREE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    // The tree indexes coarse Y cells. Reject only strict gaps,
                    // preserving endpoint contacts and collinear overlaps.
                    if sj.x_segment.is_not_intersect_y_range(&range) {
                        #[cfg(feature = "audit_counts")]
                        crate::audit_counts::REJECT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                    let (this_index, scan_index, this, scan) = if si.x_segment < sj.x_segment {
                        (i, sj.id, &si.x_segment, &sj.x_segment)
                    } else {
                        (sj.id, i, &sj.x_segment, &si.x_segment)
                    };

                    let is_round = Self::cross(
                        this_index,
                        scan_index,
                        this,
                        scan,
                        &mut self.marks,
                        radius_squared,
                    );

                    need_to_fix = is_round || need_to_fix;
                };
                for sj in tree.iter_by_range(si_range, time) {
                    check(sj);
                }
                if let Some(fine) = &mut fine {
                    let lo = fine.index(range.min);
                    let hi = fine.index(range.max);
                    fine.visit(lo, hi, |id| {
                        let earlier = &segments[id];
                        if earlier.x_segment.b.x < time {
                            return false;
                        }
                        check(earlier.id_segment(id));
                        true
                    });
                    if hi - lo <= 1 {
                        fine.insert(lo, i);
                        continue;
                    }
                }

                tree.insert_by_range(si_range, si.id_segment(i));
            }

            if self.marks.is_empty() {
                return any_intersection;
            }

            any_intersection = true;
            tree.clear();

            self.apply(segments, &mut reusable_buffer, solver, store);

            snap_radius.increment();
        }

        any_intersection
    }
}

impl<I: IntNumber> From<LineRange<I>> for SegRange<I> {
    #[inline]
    fn from(value: LineRange<I>) -> Self {
        Self {
            min: value.min,
            max: value.max,
        }
    }
}

trait VerticalRange {
    type Int: IntNumber;

    fn ver_range(&self) -> Option<LineRange<Self::Int>>;
}

impl<I: IntNumber, C: Send, D: Send> VerticalRange for Vec<Segment<C, I, D>> {
    type Int = I;

    fn ver_range(&self) -> Option<LineRange<I>> {
        let mut min_y = self.first()?.x_segment.a.y;
        let mut max_y = min_y;

        for edge in self.iter() {
            min_y = min_y.min(edge.x_segment.a.y);
            max_y = max_y.max(edge.x_segment.a.y);
            min_y = min_y.min(edge.x_segment.b.y);
            max_y = max_y.max(edge.x_segment.b.y);
        }

        Some(LineRange {
            min: min_y,
            max: max_y,
        })
    }
}

impl<I: IntNumber, C: Send, D: Send> Segment<C, I, D> {
    #[inline]
    fn id_segment(&self, id: usize) -> IdSegment<I> {
        IdSegment {
            id,
            x_segment: self.x_segment,
        }
    }
}

#[cfg(test)]
mod hierarchy_tests {
    use super::*;
    use crate::segm::boolean::ShapeCountBoolean;
    use i_float::int::point::IntPoint;

    #[test]
    fn each_short_interval_is_visited_once_including_parent_boundaries() {
        let mut fine = FineTree {
            origin: -1024i64,
            shift: 1,
            parents: (0..32).map(|_| Parent::default()).collect(),
        };
        for lo in 0..1024 {
            fine.insert(lo, lo);
        }
        for lo in 0..1024usize {
            for hi in [lo, (lo + 33).min(1023), 1023] {
                let mut ids = Vec::new();
                fine.visit(lo, hi, |id| {
                    ids.push(id);
                    true
                });
                assert!(ids.into_iter().eq(lo.saturating_sub(1)..=hi));
            }
        }
        fine.visit(0, 1023, |id| id % 3 == 0);
        let mut remaining = Vec::new();
        fine.visit(0, 1023, |id| {
            remaining.push(id);
            false
        });
        assert!(remaining.into_iter().eq((0..1024).step_by(3)));
        assert!(fine.parents.iter().all(|p| p.occupied == 0));
    }

    #[test]
    fn leaf_boundaries_and_parent_spans_match_list() {
        let edge = |x, y, u, v| Segment {
            x_segment: XSegment {
                a: IntPoint::new(x, y),
                b: IntPoint::new(u, v),
            },
            count: ShapeCountBoolean::SUBJ_DIRECT,
            data: (),
        };
        let mut edges: Vec<_> = (0..2048).map(|i| edge(-100, i - 1024, 100, i - 1024)).collect();
        edges.extend([
            edge(-120, -1000, -45, 1010),
            edge(0, -1024, 0, 1023),
            edge(0, 1023, 120, 1023),
            edge(5, -961, 50, -960),
            edge(100, -10, 100, 80),
        ]);
        edges.sort_unstable();
        let fine = FineTree::<i32>::new(&edges, -1024, 1023).unwrap();
        assert_eq!((fine.index(-961), fine.index(-960)), (31, 32));
        let split = |solver| {
            let mut group = edges.clone();
            SplitSolver::new().split_segments(&mut group, &solver);
            group
                .into_iter()
                .map(|s| (s.x_segment, s.count))
                .collect::<Vec<_>>()
        };
        assert_eq!(split(Solver::TREE), split(Solver::LIST));
    }
}
