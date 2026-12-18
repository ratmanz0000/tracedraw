use crate::core::edge_data::OverlayEdgeData;
use crate::core::integer::OverlayInt;
use crate::core::solver::Solver;
use crate::segm::segment::Segment;
use crate::segm::winding::WindingCount;
use crate::split::fragment::Fragment;
use crate::split::grid_layout::{BorderVSegment, FragmentBuffer, GridLayout};
use crate::split::line_mark::LineMark;
use crate::split::snap_radius::SnapRadius;
use crate::split::solver::SplitSolver;
use alloc::vec::Vec;
use i_float::int::number::wide_int::WideIntNumber;

impl<I> SplitSolver<I>
where
    I: OverlayInt,
{
    pub(super) fn fragment_split<C: WindingCount, D: OverlayEdgeData<C>>(
        &mut self,
        snap_radius: SnapRadius,
        segments: &mut Vec<Segment<C, I, D>>,
        solver: &Solver,
        store: &mut D::Store,
    ) -> bool {
        let layout =
            if let Some(layout) = GridLayout::new(segments.iter().map(|it| it.x_segment), segments.len()) {
                layout
            } else {
                return self.tree_split(snap_radius, segments, solver, store);
            };

        let mut reusable_buffer = Vec::new();
        let mut grid = None;
        let mut points = Vec::new();
        let mut by_y = Vec::new();
        let mut order = Vec::new();
        let mut strips = Vec::new();
        let mut pending = Vec::new();

        let mut need_to_fix = true;
        let mut any_intersection = false;

        let mut snap_radius = snap_radius;

        while need_to_fix && segments.len() > 2 {
            self.marks.clear();

            let radius = snap_radius.radius_squared::<I>();
            need_to_fix = false;
            pending.clear();
            let mut start = 0;
            // Keep small explicit Frag calls on the original grid path.
            if segments.len() < 256 {
                pending.push(0..segments.len());
                start = segments.len();
            }
            while start < segments.len() {
                let mut end = start + 1;
                let mut right = segments[start].x_segment.b.x;
                // A running maximum keeps transitive overlaps together. Equal
                // boundaries can contain a T junction or a vertical overlap.
                while end < segments.len() && segments[end].x_segment.a.x <= right {
                    right = right.max(segments[end].x_segment.b.x);
                    end += 1;
                }
                let group = &segments[start..end];
                let result = if let Some((slope, shift)) = Self::strip_direction(group) {
                    let checkpoint = self.marks.len();
                    let result = self.strip_split(group, start, radius, &mut strips, slope, shift);
                    if result.is_none() {
                        self.marks.truncate(checkpoint);
                    }
                    #[cfg(feature = "audit_counts")]
                    if result.is_some() {
                        crate::audit_counts::STRIP
                            .fetch_add(group.len(), core::sync::atomic::Ordering::Relaxed);
                    }
                    result.or_else(|| self.local_split(group, start, radius, &mut by_y))
                } else {
                    self.local_split(group, start, radius, &mut by_y)
                };
                // Failed projections have already rolled back their marks.
                let result = result.or_else(|| {
                    if !Self::use_wide(group.len()) {
                        self.compact_y_split(group, start, radius, &mut order)
                    } else {
                        None
                    }
                });
                match result {
                    Some(rounded) => need_to_fix |= rounded,
                    None => pending.push(start..end),
                }
                start = end;
            }
            if !pending.is_empty() {
                let buffer = grid.get_or_insert_with(|| FragmentBuffer::new(layout));
                buffer.init_fragment_buffer(
                    pending
                        .iter()
                        .flat_map(|r| segments[r.clone()].iter().map(|it| it.x_segment)),
                );
                for range in pending.drain(..) {
                    #[cfg(feature = "audit_counts")]
                    crate::audit_counts::GRID.fetch_add(range.len(), core::sync::atomic::Ordering::Relaxed);
                    for i in range {
                        buffer.add_segment(i, segments[i].x_segment);
                    }
                }
                #[cfg(feature = "audit_counts")]
                crate::audit_counts::FRAGMENTS.fetch_add(
                    buffer.groups.iter().map(Vec::len).sum(),
                    core::sync::atomic::Ordering::Relaxed,
                );
                need_to_fix |= self.process(radius, buffer, solver);

                #[cfg(debug_assertions)]
                debug_assert!(buffer.is_on_border_sorted());
                let mut j = 0;
                while j < buffer.on_border.len() {
                    let j0 = j;
                    let x = buffer.on_border[j].x;
                    j += 1;
                    while j < buffer.on_border.len() && x == buffer.on_border[j].x {
                        j += 1;
                    }

                    // Segments ending at the border are stored in the left group.
                    // on_border contains only borders with a positive group index.
                    let index = buffer.layout.index(x) - 1;
                    if let Some(fragments) = buffer.groups.get(index) {
                        self.on_border_split(x, fragments, &mut buffer.on_border[j0..j], &mut points);
                    }
                }
                buffer.clear();
            }

            if self.marks.is_empty() {
                return any_intersection;
            }

            any_intersection = true;

            self.apply(segments, &mut reusable_buffer, solver, store);

            snap_radius.increment();
        }

        any_intersection
    }

    // Choose a shear for the broad phase only. Perpendicular edges vote
    // for the same direction. Sampling changes cost, never eligibility
    // for intersection: the actual interval of every edge is checked.
    fn strip_direction<C, D>(group: &[Segment<C, I, D>]) -> Option<(I::Wide, u32)> {
        if group.len() < 2048 {
            return None;
        }
        let mut votes = [0u8; 17];
        let mut falling = 0;
        let mut scale = I::Wide::ZERO;
        for t in 0..16 {
            let e = group[t * (group.len() / 16) + t].x_segment;
            let dx = e.b.x.to_wide() - e.a.x.to_wide();
            let dy = e.b.y.max(e.a.y).to_wide() - e.b.y.min(e.a.y).to_wide();
            let major = dx.max(dy);
            let minor = dx.min(dy);
            if minor == I::Wide::ZERO {
                if t == 4 && scale == I::Wide::ZERO {
                    return None;
                }
                continue;
            }
            let k = (((minor << 3) + (major >> 1)) / major).to_usize();
            if k == 0 {
                continue;
            }
            let positive = (e.b.y > e.a.y) == (dx >= dy);
            if k == 8 && e.a.y > e.b.y {
                falling += 1;
            }
            votes[if positive || k == 8 { 8 + k } else { 8 - k }] += 1;
            scale = scale.max(major);
        }
        let (index, &count) = votes.iter().enumerate().max_by_key(|&(_, v)| v)?;
        if count < 12 {
            return None;
        }
        let index = if index == 16 && falling > count / 2 {
            0
        } else {
            index
        };
        let k = I::Wide::from_usize(index) - I::Wide::from_usize(8);
        // A strip has power-of-two width. Its key fits Wide even at the
        // integer engine's coordinate limits (coefficients at most 8).
        Some((k, ((scale << 4) - I::Wide::ONE).ilog2() + 1))
    }

    fn strip_split<C, D>(
        &mut self,
        group: &[Segment<C, I, D>],
        base: usize,
        radius: I::WideUInt,
        strips: &mut Vec<Vec<usize>>,
        slope: I::Wide,
        shift: u32,
    ) -> Option<bool> {
        let bins = (group.len() / 8).clamp(64, 4096).next_power_of_two();
        strips.resize_with(bins.max(strips.len()), Vec::new);
        for bin in strips.iter_mut().take(bins) {
            bin.clear();
        }
        let mask = I::Wide::from_usize(bins - 1);
        let mut rounded = false;
        for (i, item) in group.iter().enumerate() {
            let e = &item.x_segment;
            let a = ((e.a.y.to_wide() << 3) - slope * e.a.x.to_wide()) >> shift;
            let b = ((e.b.y.to_wide() << 3) - slope * e.b.x.to_wide()) >> shift;
            let low = a.min(b);
            let high = a.max(b);
            if high - low > I::Wide::ONE {
                return None;
            }
            let slot = (low & mask).to_usize();
            let range = e.y_range();
            // Store each edge only at its lower strip. Any older interval
            // overlapping [low,high] must start in [low-1,high]. Hash
            // collisions only add candidates. Input is ordered by start x.
            let mut key = low - I::Wide::ONE;
            while key <= high {
                let bin = &mut strips[(key & mask).to_usize()];
                let mut j = 0;
                while j < bin.len() {
                    let earlier = bin[j];
                    let prev = &group[earlier].x_segment;
                    if prev.b.x < e.a.x {
                        bin.swap_remove(j);
                        continue;
                    }
                    // Two nonvertical edges touching only at the common
                    // x boundary cannot require an interior split. Keep
                    // the edge live for vertical segments with this x.
                    let endpoint_only = prev.b.x == e.a.x && e.is_not_vertical() && prev.is_not_vertical();
                    if !endpoint_only && !prev.is_not_intersect_y_range(&range) {
                        rounded |= Self::cross(base + earlier, base + i, prev, e, &mut self.marks, radius);
                    }
                    j += 1;
                }
                key = key + I::Wide::ONE;
            }
            if strips[slot].len() >= 32 {
                return None;
            }
            strips[slot].push(i);
        }
        Some(rounded)
    }

    // Keep only local IDs for large components. Probe before allocating,
    // then prove the complete forward window bound before writing marks.
    // Equal endpoints must remain candidates on both axes.
    fn compact_y_split<C, D>(
        &mut self,
        group: &[Segment<C, I, D>],
        base: usize,
        radius: I::WideUInt,
        order: &mut Vec<u32>,
    ) -> Option<bool> {
        const WINDOW: usize = 16;
        let n = u32::try_from(group.len()).ok()?;
        let pivot = group.get(group.len() / 2)?.x_segment.a.y;
        let mut hits = 0;
        for edge in group {
            let r = edge.x_segment.y_range();
            if r.min <= pivot && pivot <= r.max {
                hits += 1;
                if hits > WINDOW {
                    return None;
                }
            }
        }
        order.clear();
        order.try_reserve_exact(group.len()).ok()?;
        order.extend(0..n);
        let edge = |id: u32| &group[id as usize].x_segment;
        order.sort_unstable_by_key(|&id| edge(id).y_range().min);
        for (&a, &b) in order.iter().zip(order.iter().skip(WINDOW)) {
            if edge(a).y_range().max >= edge(b).y_range().min {
                return None;
            }
        }
        #[cfg(feature = "audit_counts")]
        crate::audit_counts::Y.fetch_add(group.len(), core::sync::atomic::Ordering::Relaxed);
        let mut rounded = false;
        for (k, &i) in order.iter().enumerate() {
            let a = edge(i);
            let top = a.y_range().max;
            for &j in &order[k + 1..] {
                let b = edge(j);
                if b.y_range().min > top {
                    break;
                }
                if a.b.x < b.a.x || b.b.x < a.a.x {
                    continue;
                }
                rounded |= self.local_pair(base + i as usize, base + j as usize, a, b, radius);
            }
        }
        Some(rounded)
    }

    #[inline]
    fn local_pair(
        &mut self,
        i: usize,
        j: usize,
        a: &crate::geom::x_segment::XSegment<I>,
        b: &crate::geom::x_segment::XSegment<I>,
        radius: I::WideUInt,
    ) -> bool {
        // Both closed bounding boxes overlap. For perpendicular
        // axis edges the crossing is exact, even at a T junction.
        let axes = if a.a.y == a.b.y && b.a.x == b.b.x {
            Some((a, i, b, j))
        } else if b.a.y == b.b.y && a.a.x == a.b.x {
            Some((b, j, a, i))
        } else {
            None
        };
        if let Some((h, hi, v, vi)) = axes {
            #[cfg(feature = "audit_counts")]
            crate::audit_counts::AXIS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let point = i_float::int::point::IntPoint::new(v.a.x, h.a.y);
            if point.x != h.a.x && point.x != h.b.x {
                self.marks.push(LineMark { index: hi, point });
            }
            if point.y != v.a.y && point.y != v.b.y {
                self.marks.push(LineMark { index: vi, point });
            }
            return false;
        }
        if i < j {
            Self::cross(i, j, a, b, &mut self.marks, radius)
        } else {
            Self::cross(j, i, b, a, &mut self.marks, radius)
        }
    }

    // Count spans past 8 and 16 successors. The three bands bound the
    // number of X candidates without sorting or relying on a sample.
    fn cheap_x<C, D>(group: &[Segment<C, I, D>]) -> bool {
        if group.len() <= 32 {
            return true;
        }
        let mut budget = group.len() / 2;
        for (i, (a, b)) in group.iter().zip(group.iter().skip(8)).enumerate() {
            let end = a.x_segment.b.x;
            if end < b.x_segment.a.x {
                continue;
            }
            if group.get(i + 32).is_some_and(|e| end >= e.x_segment.a.x) {
                return false;
            }
            let cost = if group.get(i + 16).is_some_and(|e| end >= e.x_segment.a.x) {
                3
            } else {
                1
            };
            if cost > budget {
                return false;
            }
            budget -= cost;
        }
        true
    }

    // Wide keeps both endpoints next to the ID. Switch to four-byte IDs
    // when this workspace would exceed 3 MiB, including tuple padding.
    fn use_wide(count: usize) -> bool {
        count <= (3 * 1024 * 1024) / core::mem::size_of::<(I, I, usize)>()
    }

    // Collect marks in the original index space. All components share the
    // same apply, data store, snap progression and subsequent fill sweep.
    fn local_split<C, D>(
        &mut self,
        group: &[Segment<C, I, D>],
        base: usize,
        radius: I::WideUInt,
        by_y: &mut Vec<(I, I, usize)>,
    ) -> Option<bool> {
        let mut rounded = false;
        if Self::cheap_x(group) {
            #[cfg(feature = "audit_counts")]
            crate::audit_counts::X.fetch_add(group.len(), core::sync::atomic::Ordering::Relaxed);
            for (i, item) in group.iter().enumerate() {
                let a = &item.x_segment;
                let range = a.y_range();
                for (j, next) in group.iter().enumerate().skip(i + 1) {
                    let b = &next.x_segment;
                    if a.b.x < b.a.x {
                        break;
                    }
                    if !b.is_not_intersect_y_range(&range) {
                        rounded |= self.local_pair(base + i, base + j, a, b, radius);
                    }
                }
            }
            return Some(rounded);
        }
        // Larger groups use the compact index instead of endpoint tuples.
        if !Self::use_wide(group.len()) {
            return None;
        }
        // A large component with many overlapping y intervals benefits
        // from the grid's x filtering. Probe a horizontal line first, then
        // check the exact window if this cheap rejection was inconclusive.
        let large = group.len() >= 4096;
        let window = if large { 16 } else { 64 };
        if large {
            let pivot = group[group.len() / 2].x_segment.a.y;
            let mut hits = 0;
            for s in group {
                let r = s.x_segment.y_range();
                if r.min <= pivot && r.max >= pivot {
                    hits += 1;
                    if hits > window {
                        return None;
                    }
                }
            }
        }
        by_y.clear();
        by_y.try_reserve_exact(group.len()).ok()?;
        by_y.extend(group.iter().enumerate().map(|(i, s)| {
            let r = s.x_segment.y_range();
            (r.min, r.max, i)
        }));
        by_y.sort_unstable_by_key(|e| e.0);
        if by_y.iter().zip(by_y.iter().skip(window)).any(|(a, b)| a.1 >= b.0) {
            return None;
        }
        #[cfg(feature = "audit_counts")]
        crate::audit_counts::Y.fetch_add(group.len(), core::sync::atomic::Ordering::Relaxed);
        for (k, &(_, top, i)) in by_y.iter().enumerate() {
            let a = &group[i].x_segment;
            for &(bottom, _, j) in &by_y[k + 1..] {
                if bottom > top {
                    break;
                }
                let b = &group[j].x_segment;
                if a.b.x < b.a.x || b.b.x < a.a.x {
                    continue;
                }
                rounded |= self.local_pair(base + i, base + j, a, b, radius);
            }
        }
        Some(rounded)
    }

    #[inline]
    fn process(
        &mut self,
        radius_squared: I::WideUInt,
        buffer: &mut FragmentBuffer<I>,
        _solver: &Solver,
    ) -> bool {
        #[cfg(feature = "allow_multithreading")]
        {
            if _solver.multithreading.is_some() {
                return self.parallel_split(radius_squared, buffer);
            }
        }

        self.serial_split(radius_squared, buffer)
    }

    #[inline]
    fn serial_split(&mut self, radius_squared: I::WideUInt, buffer: &mut FragmentBuffer<I>) -> bool {
        let mut is_any_round = false;
        for group in buffer.groups.iter_mut() {
            if group.is_empty() {
                continue;
            }
            let any_round = Self::bin_split(radius_squared, group, &mut self.marks);
            is_any_round = is_any_round || any_round;
        }
        is_any_round
    }

    #[cfg(feature = "allow_multithreading")]
    fn parallel_split(&mut self, radius_squared: I::WideUInt, buffer: &mut FragmentBuffer<I>) -> bool {
        use rayon::iter::IntoParallelRefMutIterator;
        use rayon::iter::ParallelIterator;

        struct TaskResult<I: OverlayInt> {
            any_round: bool,
            marks: Vec<LineMark<I>>,
        }

        debug_assert!(!buffer.groups.is_empty(), "groups.len() >= 1");
        let marks_capacity = self.marks.capacity() / buffer.groups.len();

        let results: Vec<TaskResult<I>> = buffer
            .groups
            .par_iter_mut()
            .map(|group| {
                let mut marks = Vec::with_capacity(marks_capacity);
                let any_round = Self::bin_split(radius_squared, group, &mut marks);
                TaskResult { any_round, marks }
            })
            .collect();

        let mut is_any_round = false;
        let mut size = 0;
        for result in results.iter() {
            is_any_round = is_any_round || result.any_round;
            size += result.marks.len();
        }

        if size == 0 {
            return false;
        }

        self.marks.reserve(size);

        for mut result in results.into_iter() {
            self.marks.append(&mut result.marks);
        }

        is_any_round
    }

    fn bin_split(
        radius_squared: I::WideUInt,
        fragments: &mut [Fragment<I>],
        marks: &mut Vec<LineMark<I>>,
    ) -> bool {
        if fragments.len() < 2 {
            return false;
        }

        fragments.sort_unstable_by_key(|a| a.rect.min_y);

        let mut any_round = false;

        for (i, fi) in fragments.iter().enumerate().take(fragments.len() - 1) {
            for fj in fragments.iter().skip(i + 1) {
                if fi.rect.max_y < fj.rect.min_y {
                    break;
                }
                if !fi.rect.is_intersect_border_include(&fj.rect) {
                    continue;
                }

                // MARK: the intersection, ensuring the right order for deterministic results

                let is_round = if fi.x_segment < fj.x_segment {
                    Self::cross_fragments(fi, fj, radius_squared, marks)
                } else {
                    Self::cross_fragments(fj, fi, radius_squared, marks)
                };

                any_round = any_round || is_round
            }
        }

        any_round
    }

    fn on_border_split(
        &mut self,
        border_x: I,
        fragments: &[Fragment<I>],
        vertical_segments: &mut [BorderVSegment<I>],
        points: &mut Vec<i_float::int::point::IntPoint<I>>,
    ) {
        points.clear();
        for fragment in fragments.iter() {
            if fragment.x_segment.b.x == border_x {
                points.push(fragment.x_segment.b)
            }
        }

        if points.is_empty() {
            return;
        }

        points.sort_unstable_by_key(|p0| p0.y);
        vertical_segments.sort_by_key(|s0| s0.y_range.min);

        let mut i = 0;
        for s in vertical_segments.iter() {
            while i < points.len() && points[i].y <= s.y_range.min {
                i += 1;
            }
            let mut j = i;
            while j < points.len() && points[j].y < s.y_range.max {
                self.marks.push(LineMark {
                    index: s.id,
                    point: points[j],
                });
                j += 1;
            }
        }
    }

    fn cross_fragments(
        fi: &Fragment<I>,
        fj: &Fragment<I>,
        radius_squared: I::WideUInt,
        marks: &mut Vec<LineMark<I>>,
    ) -> bool {
        // Fragments select candidate pairs; marks belong to the complete segments.
        // Repeated marks from different columns are deduplicated in apply().
        Self::cross(
            fi.index,
            fj.index,
            &fi.x_segment,
            &fj.x_segment,
            marks,
            radius_squared,
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::core::solver::Solver;
    use crate::geom::x_segment::XSegment;
    use crate::segm::boolean::ShapeCountBoolean;
    use crate::segm::segment::Segment;
    use crate::split::grid_layout::GridLayout;
    use crate::split::solver::SplitSolver;
    use alloc::vec::Vec;
    use i_float::int::point::IntPoint;

    #[test]
    fn projected_pairs_match_exhaustive_search() {
        let mut state = 971u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as i32 & 255
        };
        let edge = |x, y, dx, dy| Segment {
            x_segment: XSegment {
                a: IntPoint::new(x, y),
                b: IntPoint::new(x + dx, y + dy),
            },
            count: ShapeCountBoolean::SUBJ_DIRECT,
            data: (),
        };
        for slope in [-8i64, -5, 1, 4, 8] {
            let mut input = alloc::vec![
                edge(-8, 0, 8, 0),
                edge(0, -2, 0, 4),
                edge(0, 0, 8, 3),
                edge(-2, 0, 4, 0),
                edge(0, 0, 0, 1),
                edge(0, 1, 0, 4),
                edge(0, -512, 1, 2)
            ];
            for _ in 0..512 {
                let x = random() - 128;
                let y = random() - 128;
                let dx = random() % 5;
                let dy = if dx == 0 {
                    1 + random() % 3
                } else {
                    random() % 7 - 3
                };
                input.push(edge(x, y, dx, dy));
            }
            input.sort_unstable();
            let mut expected = Vec::new();
            let mut rounded = false;
            for (i, a) in input.iter().enumerate() {
                for (j, b) in input.iter().enumerate().skip(i + 1) {
                    let u = &a.x_segment;
                    let v = &b.x_segment;
                    if u.b.x >= v.a.x && !v.is_not_intersect_y_range(&u.y_range()) {
                        rounded |= SplitSolver::cross(7 + i, 7 + j, u, v, &mut expected, 1);
                    }
                }
            }
            let mut splitter = SplitSolver::<i32>::new();
            assert_eq!(
                splitter.strip_split(&input, 7, 1, &mut Vec::new(), slope, 6),
                Some(rounded)
            );
            let sorted = |marks: Vec<crate::split::line_mark::LineMark<i32>>| {
                let mut pairs: Vec<_> = marks.into_iter().map(|m| (m.index, m.point)).collect();
                pairs.sort_unstable();
                pairs
            };
            assert_eq!(sorted(expected), sorted(splitter.marks));
        }
    }

    #[test]
    fn strip_fallback_preserves_earlier_groups_and_snap_passes() {
        let edge = |x, y, dx, dy| Segment {
            x_segment: XSegment {
                a: IntPoint::new(x, y),
                b: IntPoint::new(x + dx, y + dy),
            },
            count: ShapeCountBoolean::SUBJ_DIRECT,
            data: (),
        };
        let mut input = alloc::vec![edge(-80, 0, 20, 20), edge(-80, 20, 20, -20)];
        for i in 0..1100 {
            let x = 8 * i;
            input.push(edge(x, 0, 8, 8));
            input.push(edge(x, 7, 8, -7));
        }
        // An unsampled vertical outlier forces a retry after many marks.
        input.push(edge(8799, -30, 0, 60));
        input.sort_unstable();
        let (k, shift) = SplitSolver::<i32>::strip_direction(&input[2..]).unwrap();
        let mut trial = SplitSolver::<i32>::new();
        assert_eq!(
            trial.strip_split(&input[2..], 2, 1, &mut Vec::new(), k, shift),
            None
        );
        assert!(!trial.marks.is_empty());
        let split = |solver| {
            let mut s = input.clone();
            SplitSolver::new().split_segments(&mut s, &solver);
            s.into_iter().map(|e| (e.x_segment, e.count)).collect::<Vec<_>>()
        };
        assert_eq!(split(Solver::FRAG), split(Solver::LIST));
    }

    #[test]
    fn reused_y_sweep_matches_all_pairs() {
        let mut scratch = Vec::new();
        for n in [1024, 511, 512, 768] {
            let mut input: Vec<_> = (0..n)
                .map(|i| {
                    let y = ((i * 37) % (n / 2)) * 16 - 4096;
                    let (lo, hi) = if i < n / 2 { (y, y + 8) } else { (y + 8, y) };
                    Segment {
                        x_segment: XSegment {
                            a: IntPoint::new(i, lo),
                            b: IntPoint::new(4096 + i, hi),
                        },
                        count: ShapeCountBoolean::SUBJ_DIRECT,
                        data: (),
                    }
                })
                .collect();
            // Crossings, shared corners, T junctions and collinear overlaps.
            for (x, y, u, v) in [
                (0, 20000, 8, 20000),
                (0, 20000, 0, 20005),
                (2, 19999, 2, 20001),
                (4, 20000, 4, 20004),
                (6, 20000, 10, 20000),
                (8, 19999, 8, 20001),
            ] {
                input.push(Segment {
                    x_segment: XSegment {
                        a: IntPoint::new(x, y),
                        b: IntPoint::new(u, v),
                    },
                    count: ShapeCountBoolean::SUBJ_DIRECT,
                    data: (),
                });
            }
            input.sort_unstable();
            let mut expected = Vec::new();
            let mut rounded = false;
            for (i, a) in input.iter().enumerate() {
                for (j, b) in input.iter().enumerate().skip(i + 1) {
                    if a.x_segment.b.x >= b.x_segment.a.x
                        && !b.x_segment.is_not_intersect_y_range(&a.x_segment.y_range())
                    {
                        rounded |= SplitSolver::cross(i, j, &a.x_segment, &b.x_segment, &mut expected, 1);
                    }
                }
            }
            let mut solver = SplitSolver::<i32>::new();
            assert_eq!(solver.local_split(&input, 0, 1, &mut scratch), Some(rounded));
            let sorted = |marks: Vec<crate::split::line_mark::LineMark<i32>>| {
                let mut pairs: Vec<_> = marks.into_iter().map(|m| (m.index, m.point)).collect();
                pairs.sort_unstable();
                pairs
            };
            assert!(!expected.is_empty());
            assert_eq!(sorted(solver.marks), sorted(expected));
        }
    }

    #[test]
    fn large_local_sweep_falls_back_before_emitting_marks() {
        let mut group: Vec<_> = (0..4096)
            .map(|i| Segment {
                x_segment: XSegment {
                    a: IntPoint::new(0, i * 2),
                    b: IntPoint::new(120, i * 2 + 1),
                },
                count: ShapeCountBoolean::SUBJ_DIRECT,
                data: (),
            })
            .collect();
        let mut splitter = SplitSolver::new();
        let mut scratch = Vec::new();
        assert_eq!(splitter.local_split(&group, 0, 1u64, &mut scratch), Some(false));
        // A dense pocket away from the probe must still be detected.
        group[0].x_segment.b.y = 32;
        assert_eq!(splitter.local_split(&group, 0, 1u64, &mut scratch), None);
        assert!(splitter.marks.is_empty());
        group[0].x_segment.b.y = 31;
        // The first crossing is (8, 31/15), requiring another snap pass.
        assert_eq!(splitter.local_split(&group, 0, 1u64, &mut scratch), Some(true));
        assert!(
            splitter
                .marks
                .iter()
                .any(|m| m.index == 0 && m.point == IntPoint::new(8, 2))
        );
    }

    #[test]
    fn compact_windows_match_list_and_reject_late_crowding_without_marks() {
        let edge = |x, y, u, v| Segment {
            x_segment: XSegment {
                a: IntPoint::new(x, y),
                b: IntPoint::new(u, v),
            },
            count: ShapeCountBoolean::SUBJ_DIRECT,
            data: (),
        };
        let mut input = Vec::new();
        for row in 0..128 {
            let y = row * 64 - 4096;
            input.extend([
                edge(-20, y, 20, y + 8),
                edge(-20, y + 8, 20, y),
                edge(0, y, 0, y + 4),
                edge(0, y + 4, 20, y + 4),
                edge(5, y + 4, 25, y + 4),
            ]);
        }
        input.sort_unstable();
        let mut trial = SplitSolver::<i32>::new();
        let mut ids = Vec::new();
        let mut reference = Vec::new();
        let mut rounded = false;
        for (i, a) in input.iter().enumerate() {
            for (j, b) in input.iter().enumerate().skip(i + 1) {
                if b.x_segment.a.x <= a.x_segment.b.x
                    && !b.x_segment.is_not_intersect_y_range(&a.x_segment.y_range())
                {
                    rounded |=
                        SplitSolver::cross(i + 9, j + 9, &a.x_segment, &b.x_segment, &mut reference, 1);
                }
            }
        }
        assert_eq!(trial.compact_y_split(&input, 9, 1, &mut ids), Some(rounded));
        let sorted = |marks: Vec<crate::split::line_mark::LineMark<i32>>| {
            let mut pairs: Vec<_> = marks.into_iter().map(|m| (m.index, m.point)).collect();
            pairs.sort_unstable();
            pairs
        };
        assert_eq!(sorted(trial.marks), sorted(reference));
        let mut trial = SplitSolver::<i32>::new();
        input.extend((0..17).map(|i| edge(30 + i, 5000, 90, 5001 + i)));
        assert_eq!(trial.compact_y_split(&input, 9, 1, &mut ids), None);
        assert!(trial.marks.is_empty());
    }

    #[test]
    fn window_cost_and_scratch_boundary() {
        let limit = 3 * 1024 * 1024 / core::mem::size_of::<(i64, i64, usize)>();
        assert!(SplitSolver::<i64>::use_wide(limit));
        assert!(!SplitSolver::<i64>::use_wide(limit + 1));
        let mut input: Vec<_> = (0..256)
            .map(|i| Segment {
                x_segment: XSegment {
                    a: IntPoint::new(i, 0),
                    b: IntPoint::new(i + 1, 1),
                },
                count: ShapeCountBoolean::SUBJ_DIRECT,
                data: (),
            })
            .collect();
        input[0].x_segment.b.x = 31;
        assert!(SplitSolver::<i32>::cheap_x(&input));
        input[0].x_segment.b.x = 32;
        assert!(!SplitSolver::<i32>::cheap_x(&input));
        for item in &mut input {
            item.x_segment.b.x = item.x_segment.a.x + 9;
        }
        assert!(!SplitSolver::<i32>::cheap_x(&input));
    }

    #[test]
    fn wide_to_compact_boundary_preserves_exact_crossings() {
        let limit = 3 * 1024 * 1024 / core::mem::size_of::<(i64, i64, usize)>();
        for pairs in [limit / 2, limit / 2 + 1] {
            let mut edges = Vec::new();
            for i in 0..pairs {
                let y = i as i64 * 16 - 500_000;
                for (a, b) in [
                    (IntPoint::new(-200, y), IntPoint::new(200, y)),
                    (IntPoint::new(0, y - 1), IntPoint::new(0, y + 1)),
                ] {
                    edges.push(Segment {
                        x_segment: XSegment { a, b },
                        count: ShapeCountBoolean::SUBJ_DIRECT,
                        data: (),
                    });
                }
            }
            SplitSolver::<i64>::new().split_segments(&mut edges, &Solver::FRAG);
            assert_eq!(edges.len(), 4 * pairs);
            assert!(edges.iter().all(|e| {
                let a = e.x_segment.a;
                let b = e.x_segment.b;
                (a.x == 0 && a.y % 16 == 0) || (b.x == 0 && b.y % 16 == 0)
            }));
        }
    }

    #[test]
    fn large_sparse_y_and_chained_x_keep_endpoint_contacts() {
        for vertical in [true, false] {
            let mut input = Vec::new();
            for k in 0..16385 {
                let (x, y, w) = if vertical {
                    (0, k * 10, 1000)
                } else {
                    (k * 10, 0, 10)
                };
                for (a, b) in [
                    (IntPoint::new(x, y), IntPoint::new(x + w, y)),
                    (IntPoint::new(x + w / 2, y - 1), IntPoint::new(x + w / 2, y)),
                ] {
                    input.push(Segment {
                        x_segment: XSegment { a, b },
                        count: ShapeCountBoolean::SUBJ_DIRECT,
                        data: (),
                    });
                }
            }
            let mut solver = SplitSolver::<i32>::new();
            solver.split_segments(&mut input, &Solver::FRAG);
            assert_eq!(input.len(), 3 * 16385);
        }
    }

    #[test]
    fn separated_runs_match_global_list_with_contacts_and_grid_fallback() {
        let edge = |x, y, u, v| Segment {
            x_segment: XSegment {
                a: IntPoint::new(x, y),
                b: IntPoint::new(u, v),
            },
            count: ShapeCountBoolean::SUBJ_DIRECT,
            data: (),
        };
        let mut input = alloc::vec![
            edge(-60, 0, -40, 0),
            edge(-58, 1, -56, 2),
            edge(-40, -2, -40, 2),
            edge(-55, 0, -45, 0),
            edge(-50, -2, -50, 2)
        ];
        // One group with a narrow y window and several rounded intersections.
        for k in 0..100 {
            let y = k * 20;
            input.push(edge(0, y, 20, y + 7));
            input.push(edge(5, y + 6, 18, y));
        }
        // Every interval hits the same y. This component must use the grid.
        for k in 0..80 {
            input.push(edge(100 + k, 0, 200 + k, 100));
        }
        input.push(edge(100, 50, 300, 50));
        input.push(edge(400, 0, 404, 4));
        input.push(edge(400, 4, 404, 0));
        let split = |solver| {
            let mut out = input.clone();
            SplitSolver::new().split_segments(&mut out, &solver);
            out.into_iter()
                .map(|s| (s.x_segment, s.count))
                .collect::<Vec<_>>()
        };
        let expected = split(Solver::LIST);
        assert_eq!(split(Solver::FRAG), expected);
        assert_eq!(split(Solver::TREE), expected);
        assert!(expected.iter().any(|(e, _)| e.a == IntPoint::new(-40, 0)));
        assert!(expected.iter().any(|(e, _)| e.a == IntPoint::new(402, 2)));
    }

    #[test]
    fn collinear_overlap_starts_in_a_later_column() {
        for (start, end, far_end) in [(80, 100, 150), (180, 300, 400)] {
            for slope in [-1, 0, 1] {
                let segment = |a, b, count| Segment {
                    x_segment: XSegment { a, b },
                    count: ShapeCountBoolean { subj: count, clip: 0 },
                    data: (),
                };
                let point = |x| IntPoint::new(x, slope * x);
                let padding = [
                    segment(IntPoint::new(0, 1000), IntPoint::new(far_end, 1000), 1),
                    segment(IntPoint::new(0, 2000), IntPoint::new(far_end, 2000), 1),
                ];
                let mut input = alloc::vec![
                    segment(point(0), point(end), 1),
                    segment(point(start), point(far_end), 1)
                ];
                input.extend(padding.iter().copied());
                input.sort_unstable();
                let layout = GridLayout::new(input.iter().map(|s| s.x_segment), input.len()).unwrap();
                assert!(layout.index(start) > layout.index(0));
                let mut expected = alloc::vec![
                    segment(point(0), point(start), 1),
                    segment(point(start), point(end), 2),
                    segment(point(end), point(far_end), 1),
                ];
                expected.extend(padding);
                expected.sort_unstable();
                let expected: Vec<_> = expected.iter().map(|s| (s.x_segment, s.count)).collect();
                for solver in [Solver::LIST, Solver::TREE, Solver::FRAG] {
                    let mut actual = input.clone();
                    SplitSolver::new().split_segments(&mut actual, &solver);
                    let actual: Vec<_> = actual.iter().map(|s| (s.x_segment, s.count)).collect();
                    assert_eq!(
                        actual, expected,
                        "{:?}, slope={slope}, start={start}",
                        solver.strategy
                    );
                }
            }
        }
    }

    #[test]
    fn fragments_can_report_a_crossing_outside_their_column() {
        use crate::split::grid_layout::FragmentBuffer;
        let edges = [
            XSegment {
                a: IntPoint::new(0, 0),
                b: IntPoint::new(100, 1),
            },
            XSegment {
                a: IntPoint::new(0, 1),
                b: IntPoint::new(100, 0),
            },
        ];
        let layout = GridLayout::new(edges.iter().copied(), 4).unwrap();
        assert_eq!(layout.pos(1), 32);
        let mut buffer = FragmentBuffer::new(layout);
        for (index, edge) in edges.into_iter().enumerate() {
            buffer.add_segment(index, edge);
        }
        let mut marks = Vec::new();
        // The first column's enclosures overlap, but the rounded crossing at
        // (50, 1) is in a later column. Marks belong to the complete segments.
        assert!(SplitSolver::<i32>::bin_split(
            1,
            &mut buffer.groups[0],
            &mut marks
        ));
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].index, 0);
        assert_eq!(marks[1].index, 1);
        for mark in marks {
            assert_eq!(mark.point, IntPoint::new(50, 1));
        }
    }

    // Exercise the complete splitter so the tests include selection of the border's
    // neighboring group, not just on_border_split with an already selected group.
    fn assert_border_split(edges: &[[i32; 4]], expected_verticals: &[[i32; 4]]) {
        // Keep the x range at [0, 8]. With 4..15 edges the column width is 4.
        // These isolated edges do not intersect the geometry under test.
        let padding = [[0, 100, 8, 100], [0, 102, 8, 102]];
        for dx in [-11, 0, 7] {
            let segment = |&[ax, ay, bx, by]: &[i32; 4]| Segment {
                x_segment: XSegment {
                    a: IntPoint::new(ax + dx, ay),
                    b: IntPoint::new(bx + dx, by),
                },
                count: ShapeCountBoolean::SUBJ_DIRECT,
                data: (),
            };
            let mut input: Vec<_> = edges.iter().chain(&padding).map(segment).collect();
            input.sort_unstable();
            let layout = GridLayout::new(input.iter().map(|s| s.x_segment), input.len()).unwrap();
            assert_eq!(layout.pos(1), dx + 4);
            assert_eq!(layout.pos(2), dx + 8);

            let mut expected: Vec<_> = edges
                .iter()
                .filter(|e| e[0] != e[2])
                .chain(expected_verticals)
                .chain(&padding)
                .map(segment)
                .collect();
            expected.sort_unstable();
            let expected: Vec<_> = expected.iter().map(|s| (s.x_segment, s.count)).collect();

            for solver in [Solver::LIST, Solver::TREE, Solver::FRAG] {
                for multithreading in [None, solver.multithreading] {
                    let solver = Solver {
                        multithreading,
                        ..solver
                    };
                    let mut actual = input.clone();
                    SplitSolver::new().split_segments(&mut actual, &solver);
                    let actual: Vec<_> = actual.iter().map(|s| (s.x_segment, s.count)).collect();
                    assert_eq!(
                        actual,
                        expected,
                        "strategy={:?}, dx={dx}, multithreading={}",
                        solver.strategy,
                        multithreading.is_some(),
                    );
                }
            }
        }
    }

    #[test]
    fn border_horizontal_endpoint_from_left() {
        // Cover both the first internal border and the rightmost border, where
        // the right group contains only the vertical segment.
        for x in [4, 8] {
            assert_border_split(&[[x, 0, x, 6], [0, 3, x, 3]], &[[x, 0, x, 3], [x, 3, x, 6]]);
        }
    }

    #[test]
    fn border_sloped_endpoints_at_same_point() {
        // Rising and falling edges create duplicate marks at (4, 3).
        assert_border_split(
            &[[4, 0, 4, 6], [0, 0, 4, 3], [0, 6, 4, 3]],
            &[[4, 0, 4, 3], [4, 3, 4, 6]],
        );
    }

    #[test]
    fn border_multiple_points_and_verticals() {
        assert_border_split(
            &[
                [4, 0, 4, 3],
                [4, 5, 4, 8],
                [0, 1, 4, 1],
                [0, 2, 4, 2],
                [0, 6, 4, 6],
                [0, 7, 4, 7],
            ],
            &[
                [4, 0, 4, 1],
                [4, 1, 4, 2],
                [4, 2, 4, 3],
                [4, 5, 4, 6],
                [4, 6, 4, 7],
                [4, 7, 4, 8],
            ],
        );
    }

    #[test]
    fn border_multiple_columns() {
        assert_border_split(
            &[[4, 0, 4, 6], [8, 0, 8, 6], [0, 1, 4, 1], [6, 3, 8, 3]],
            &[[4, 0, 4, 1], [4, 1, 4, 6], [8, 0, 8, 3], [8, 3, 8, 6]],
        );
    }

    #[test]
    fn border_shared_ends_and_outside_points_do_not_split() {
        assert_border_split(
            &[
                [4, 0, 4, 6],
                [0, -1, 4, -1],
                [0, 0, 4, 0],
                [0, 6, 4, 6],
                [0, 7, 4, 7],
            ],
            &[[4, 0, 4, 6]],
        );
    }

    #[test]
    fn border_endpoint_from_right() {
        // This contact is handled inside the right group by bin_split.
        assert_border_split(&[[4, 0, 4, 6], [4, 3, 8, 3]], &[[4, 0, 4, 3], [4, 3, 4, 6]]);
    }

    #[test]
    fn border_first_column_has_no_left_neighbor() {
        assert_border_split(&[[0, 0, 0, 6], [0, 3, 8, 3]], &[[0, 0, 0, 3], [0, 3, 0, 6]]);
    }
}
