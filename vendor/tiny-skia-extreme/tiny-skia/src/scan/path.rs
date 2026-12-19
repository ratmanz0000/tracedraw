// Copyright 2006 The Android Open Source Project
// Copyright 2020 Yevhenii Reizner
//
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::convert::TryFrom;

use tiny_skia_path::SaturateCast;

use crate::{FillRule, IntRect, LengthU32, Path, Rect};

use crate::blitter::Blitter;
use crate::edge::{Edge, LineEdge};
use crate::edge_builder::{BasicEdgeBuilder, ShiftedIntRect};
use crate::fixed_point::fdot6;
use crate::geom::{IntRectExt, ScreenIntRect};

#[cfg(all(not(feature = "std"), feature = "no-std-float"))]
use tiny_skia_path::NoStdFloat;

pub fn fill_path(
    path: &Path,
    fill_rule: FillRule,
    clip: &ScreenIntRect,
    blitter: &mut dyn Blitter,
) {
    if super::orthogonal::fill(path, fill_rule, clip, blitter, false) {
        return;
    }
    let ir = match conservative_round_to_int(&path.bounds()) {
        Some(v) => v,
        None => return,
    };

    let path_contained_in_clip = if let Some(bounds) = ir.to_screen_int_rect() {
        clip.contains(&bounds)
    } else {
        // If bounds cannot be converted into ScreenIntRect,
        // the path is out of clip.
        false
    };

    // TODO: SkScanClipper

    fill_path_impl(
        path,
        fill_rule,
        clip,
        ir.y(),
        ir.bottom(),
        0,
        path_contained_in_clip,
        blitter,
    );
}

// A triangle has at most two active edges. Use the regular fixed-point
// line equations but avoid allocating and sorting the general edge list.
fn fill_triangle(
    mut points: [crate::Point; 3],
    clip: &ScreenIntRect,
    shift: i32,
    blitter: &mut dyn Blitter,
) {
    points.sort_unstable_by(|a, b| a.y.total_cmp(&b.y));
    let [a, b, c] = points;
    let Some(mut long) = LineEdge::new(a, c, shift) else {
        return;
    };
    for (start, end) in [(a, b), (b, c)] {
        let Some(mut short) = LineEdge::new(start, end, shift) else {
            continue;
        };
        for y in short.first_y..=short.last_y {
            let x0 = long.rounded_x().clamp(clip.x() as i32, clip.right() as i32);
            let x1 = short
                .rounded_x()
                .clamp(clip.x() as i32, clip.right() as i32);
            if let Some(width) = LengthU32::new(x0.abs_diff(x1)) {
                blitter.blit_h(x0.min(x1) as u32, y as u32, width);
            }
            long.x = long.x.wrapping_add(long.dx);
            short.x = short.x.wrapping_add(short.dx);
        }
    }
}

// Conservative rounding function, which effectively nudges the int-rect to be slightly larger
// than Rect::round() might have produced. This is a safety-net for the scan-converter, which
// inspects the returned int-rect, and may disable clipping (for speed) if it thinks all of the
// edges will fit inside the clip's bounds. The scan-converter introduces slight numeric errors
// due to accumulated += of the slope, so this function is used to return a conservatively large
// int-bounds, and thus we will only disable clipping if we're sure the edges will stay in-bounds.
fn conservative_round_to_int(src: &Rect) -> Option<IntRect> {
    // We must use `from_ltrb`, otherwise rounding will be incorrect.
    IntRect::from_ltrb(
        round_down_to_int(src.left()),
        round_down_to_int(src.top()),
        round_up_to_int(src.right()),
        round_up_to_int(src.bottom()),
    )
}

// Bias used for conservative rounding of float rects to int rects, to nudge the irects a little
// larger, so we don't "think" a path's bounds are inside a clip, when (due to numeric drift in
// the scan-converter) we might walk beyond the predicted limits.
//
// This value has been determined trial and error: pick the smallest value (after the 0.5) that
// fixes any problematic cases (e.g. crbug.com/844457)
// NOTE: cubics appear to be the main reason for needing this slop. If we could (perhaps) have a
// more accurate walker for cubics, we may be able to reduce this fudge factor.
const CONSERVATIVE_ROUND_BIAS: f64 = 0.5 + 1.5 / fdot6::ONE as f64;

// Round the value down. This is used to round the top and left of a rectangle,
// and corresponds to the way the scan converter treats the top and left edges.
// It has a slight bias to make the "rounded" int smaller than a normal round, to create a more
// conservative int-bounds (larger) from a float rect.
fn round_down_to_int(x: f32) -> i32 {
    let mut xx = x as f64;
    xx -= CONSERVATIVE_ROUND_BIAS;
    i32::saturate_from(xx.ceil())
}

// Round the value up. This is used to round the right and bottom of a rectangle.
// It has a slight bias to make the "rounded" int smaller than a normal round, to create a more
// conservative int-bounds (larger) from a float rect.
fn round_up_to_int(x: f32) -> i32 {
    let mut xx = x as f64;
    xx += CONSERVATIVE_ROUND_BIAS;
    i32::saturate_from(xx.floor())
}

pub fn fill_path_impl(
    path: &Path,
    fill_rule: FillRule,
    clip_rect: &ScreenIntRect,
    mut start_y: i32,
    mut stop_y: i32,
    shift_edges_up: i32,
    path_contained_in_clip: bool,
    blitter: &mut dyn Blitter,
) {
    let shifted_clip = match ShiftedIntRect::new(clip_rect, shift_edges_up) {
        Some(v) => v,
        None => return,
    };

    // SuperBlitter consumes the same spans in supersampled coordinates.
    if path_contained_in_clip && path.points().len() == 3 {
        use tiny_skia_path::PathVerb::{Close, Line, Move};
        if let ([Move, Line, Line] | [Move, Line, Line, Close], [a, b, c]) =
            (path.verbs(), path.points())
        {
            fill_triangle(
                [*a, *b, *c],
                shifted_clip.shifted(),
                shift_edges_up,
                blitter,
            );
            return;
        }
    }
    if path_contained_in_clip && shift_edges_up != 0 && path.points().len() >= 32 {
        if let Some(mut edges) = vertical_edges(path, shift_edges_up) {
            if edges.len() >= 2 && edges.len() <= u32::MAX as usize - 2 {
                link(&mut edges, Vertical);
                walk_vertical(
                    fill_rule,
                    (start_y << shift_edges_up) as u32,
                    (stop_y << shift_edges_up) as u32,
                    shifted_clip.shifted().right(),
                    &mut edges,
                    blitter,
                );
            }
            return;
        }
    }
    let clip = if path_contained_in_clip {
        None
    } else {
        Some(&shifted_clip)
    };
    let mut edges = match BasicEdgeBuilder::build_edges(path, clip, shift_edges_up) {
        Some(v) => v,
        None => return, // no edges to render, just return
    };

    if shift_edges_up == 0 {
        if let [Edge::Line(a), Edge::Line(b)] = edges.as_slice() {
            if a.first_y == b.first_y
                && a.last_y == b.last_y
                && a.winding != b.winding
                && a.last_y - a.first_y >= 127
                && a.first_y >= clip_rect.y() as i32
                && a.last_y < clip_rect.bottom() as i32
            {
                fill_line_pair(a, b, clip_rect, blitter);
                return;
            }
        }
    }
    if edges.len() > u32::MAX as usize - 2 {
        return;
    }
    link(&mut edges, Edge::Line);
    start_y <<= shift_edges_up;
    stop_y <<= shift_edges_up;

    let top = shifted_clip.shifted().y() as i32;
    if !path_contained_in_clip && start_y < top {
        start_y = top;
    }

    let bottom = shifted_clip.shifted().bottom() as i32;
    if !path_contained_in_clip && stop_y > bottom {
        stop_y = bottom;
    }

    let start_y = match u32::try_from(start_y) {
        Ok(v) => v,
        Err(_) => return,
    };
    let stop_y = match u32::try_from(stop_y) {
        Ok(v) => v,
        Err(_) => return,
    };

    if edges.len() >= 32
        && edges[1..edges.len() - 1]
            .iter()
            .all(|e| matches!(e, Edge::Line(l) if l.dx == 0))
    {
        walk_vertical(
            fill_rule,
            start_y,
            stop_y,
            shifted_clip.shifted().right(),
            &mut edges,
            blitter,
        );
        return;
    }

    let right = shifted_clip.shifted().right();
    if edges.len() >= 128 {
        walk_edges::<true>(fill_rule, start_y, stop_y, right, &mut edges, blitter);
    } else {
        walk_edges::<false>(fill_rule, start_y, stop_y, right, &mut edges, blitter);
    }
}

// Two opposite edges cover one interval per row under both fill rules.
// Preserve the exact fixed-point progression while merging equal spans.
fn fill_line_pair(a: &LineEdge, b: &LineEdge, clip: &ScreenIntRect, blitter: &mut dyn Blitter) {
    let mut a = a.clone();
    let mut b = b.clone();
    let span = |l: &LineEdge, r: &LineEdge| {
        let x = l.rounded_x().clamp(clip.x() as i32, clip.right() as i32);
        let y = r.rounded_x().clamp(clip.x() as i32, clip.right() as i32);
        (x.min(y) as u32, x.abs_diff(y))
    };
    let mut start = a.first_y as u32;
    let mut run = span(&a, &b);
    for y in a.first_y + 1..=a.last_y {
        a.x += a.dx;
        b.x += b.dx;
        let next = span(&a, &b);
        if next != run {
            if let Some(rect) = ScreenIntRect::from_xywh(run.0, start, run.1, y as u32 - start) {
                blitter.blit_rect(&rect);
            }
            start = y as u32;
            run = next;
        }
    }
    if let Some(rect) = ScreenIntRect::from_xywh(run.0, start, run.1, a.last_y as u32 + 1 - start) {
        blitter.blit_rect(&rect);
    }
}

// Store just the line equation and links for contained AA contours.
struct Vertical(LineEdge);
impl core::ops::Deref for Vertical {
    type Target = LineEdge;
    fn deref(&self) -> &LineEdge {
        &self.0
    }
}
impl core::ops::DerefMut for Vertical {
    fn deref_mut(&mut self) -> &mut LineEdge {
        &mut self.0
    }
}

fn vertical_edges(path: &Path, shift: i32) -> Option<alloc::vec::Vec<Vertical>> {
    use crate::edge_builder::{combine_vertical, edge_iter, Combine, PathEdge};
    let mut count = 0;
    for edge in edge_iter(path) {
        let PathEdge::LineTo(a, b) = edge else {
            return None;
        };
        if a.y != b.y {
            if a.x != b.x {
                return None;
            }
            count += 1;
        }
    }
    let mut edges: alloc::vec::Vec<Vertical> = alloc::vec::Vec::with_capacity(count + 2);
    for edge in edge_iter(path) {
        if let PathEdge::LineTo(a, b) = edge {
            if let Some(line) = LineEdge::new(a, b, shift) {
                match edges.last_mut().map(|last| combine_vertical(&line, last)) {
                    Some(Combine::Total) => {
                        edges.pop();
                    }
                    Some(Combine::Partial) => {}
                    _ => edges.push(Vertical(line)),
                }
            }
        }
    }
    Some(edges)
}

fn link<T: core::ops::DerefMut<Target = LineEdge>>(
    edges: &mut alloc::vec::Vec<T>,
    wrap: impl Fn(LineEdge) -> T,
) {
    // Before linking, prev is free to hold the original position. This
    // preserves the stable order of coincident edges without a scratch Vec.
    if !edges.is_sorted_by(|a, b| (a.first_y, a.x) <= (b.first_y, b.x)) {
        for (index, edge) in edges.iter_mut().enumerate() {
            edge.prev = index as u32;
        }
        edges.sort_unstable_by_key(|e| (e.first_y, e.x, e.prev));
    }
    // Avoid doubling the buffer for the two sentinels.
    edges.reserve_exact(2);
    for i in 0..edges.len() {
        // 0 will be set later, so start with 1.
        edges[i].prev = i as u32;
        edges[i].next = i as u32 + 2;
    }

    const EDGE_HEAD_Y: i32 = i32::MIN;
    const EDGE_TAIL_Y: i32 = i32::MAX;

    edges.insert(
        0,
        wrap(LineEdge {
            prev: 0,
            next: 1,
            x: i64::MIN,
            first_y: EDGE_HEAD_Y,
            ..LineEdge::default()
        }),
    );

    edges.push(wrap(LineEdge {
        prev: edges.len() as u32 - 1,
        next: 0,
        first_y: EDGE_TAIL_Y,
        ..LineEdge::default()
    }));
}

// Vertical edges keep their order and coverage up to the next start or end.
// Preserve the regular walker's tie order and span boundaries: AA weights
// can depend on how two adjacent spans split a partially covered pixel.
fn walk_vertical<T: core::ops::DerefMut<Target = LineEdge>>(
    rule: FillRule,
    mut y: u32,
    stop: u32,
    right: u32,
    edges: &mut [T],
    out: &mut dyn Blitter,
) {
    let mask = if rule == FillRule::EvenOdd { 1 } else { -1 };
    let mut spans = [(0u32, 0u32); 128];
    while y < stop {
        let mut idx = edges[0].next as usize;
        let mut end = stop;
        let mut count = 0;
        let mut left = 0;
        let mut winding = 0;
        while edges[idx].first_y <= y as i32 {
            let e = &*edges[idx];
            end = end.min(e.last_y as u32 + 1);
            let x = e.rounded_x() as u32;
            if winding & mask == 0 {
                left = x;
            }
            winding += i32::from(e.winding);
            if winding & mask == 0 && x > left {
                if count == spans.len() {
                    // Drain a full buffer in row order and finish this row only.
                    end = y + 1;
                    for &(start, n) in &spans {
                        if let Some(width) = LengthU32::new(n) {
                            out.blit_h(start, y, width);
                        }
                    }
                    count = 0;
                }
                spans[count] = (left, x - left);
                count += 1;
            }
            idx = e.next as usize;
        }
        end = end.min(edges[idx].first_y as u32);
        for row in y..end {
            for &(x, n) in &spans[..count] {
                if let Some(width) = LengthU32::new(n) {
                    out.blit_h(x, row, width);
                }
            }
            if winding & mask != 0 {
                if let Some(width) = LengthU32::new(right - left) {
                    out.blit_h(left, row, width);
                }
            }
        }
        y = end;
        if y >= stop {
            break;
        }
        let mut current = edges[0].next as usize;
        while current != idx {
            let next = edges[current].next as usize;
            if edges[current].last_y < y as i32 {
                remove_edge(current, edges);
            }
            current = next;
        }
        insert_new_edges(idx, y as i32, edges);
    }
}

// Between successive edge events the active equations are linear. Keep
// them contiguous for long dense bands, preserving insertion order at ties.
#[inline(never)]
fn dense_band(y: u32, stop: u32, mask: i32, edges: &mut [Edge], out: &mut dyn Blitter) -> u32 {
    #[derive(Copy, Clone)]
    struct Active {
        x: i64,
        dx: i64,
        index: u32,
        w: i32,
    }
    let mut active = arrayvec::ArrayVec::<Active, 512>::new();
    let mut next = edges[0].next;
    let mut end = stop as i32 - 1;
    let mut total = 0;
    while edges[next as usize].first_y <= y as i32 {
        let e = edges[next as usize].as_line();
        end = end.min(e.last_y);
        if end < y as i32 + 8 || active.is_full() {
            return y;
        }
        total += i32::from(e.winding);
        active.push(Active {
            x: e.x,
            dx: e.dx,
            index: next,
            w: i32::from(e.winding),
        });
        next = e.next;
    }
    end = end.min(edges[next as usize].first_y - 1);
    if end < y as i32 + 8 || active.len() < 16 || total != 0 {
        return y;
    }
    for row in y..end as u32 {
        let mut winding = 0;
        let mut left = 0;
        for i in 0..active.len() {
            let mut e = active[i];
            let x = crate::fixed_point::fdot16::round_to_i32((e.x >> 28) as i32) as u32;
            if winding & mask == 0 {
                left = x;
            }
            winding += e.w;
            if winding & mask == 0 {
                if let Some(width) = LengthU32::new(x - left) {
                    out.blit_h(left, row, width);
                }
            }
            e.x += e.dx;
            let mut j = i;
            while j != 0 && active[j - 1].x > e.x {
                active[j] = active[j - 1];
                j -= 1;
            }
            active[j] = e;
        }
    }
    let mut prev = 0;
    for e in &active {
        edges[prev as usize].next = e.index;
        edges[e.index as usize].prev = prev;
        edges[e.index as usize].x = e.x;
        prev = e.index;
    }
    edges[prev as usize].next = next;
    edges[next as usize].prev = prev;
    end as u32
}

fn walk_edges<const DENSE: bool>(
    fill_rule: FillRule,
    start_y: u32,
    stop_y: u32,
    right_clip: u32,
    edges: &mut [Edge],
    blitter: &mut dyn Blitter,
) {
    let mut curr_y = start_y;
    let winding_mask = if fill_rule == FillRule::EvenOdd {
        1
    } else {
        -1
    };

    let mut probe = start_y;
    loop {
        if DENSE && curr_y >= probe {
            let end = dense_band(curr_y, stop_y, winding_mask, edges, blitter);
            probe = if end == curr_y { curr_y + 5 } else { end + 1 };
            curr_y = end;
        }
        // One interval can persist through many rows of a narrow stroke.
        // Leave the final row for the usual curve and edge updates.
        let a = edges[0].next as usize;
        let b = edges[a].next as usize;
        if b != 0
            && edges[b].first_y <= curr_y as i32
            && edges[edges[b].next as usize].first_y > curr_y as i32
        {
            let next = edges[b].next as usize;
            let end = edges[a]
                .last_y
                .min(edges[b].last_y)
                .min(edges[next].first_y - 1)
                .min(stop_y as i32 - 1);
            if end > curr_y as i32 + 2 && edges[a].winding != edges[b].winding {
                let mut l = edges[a].as_line().clone();
                let mut r = edges[b].as_line().clone();
                while curr_y < end as u32 {
                    let x = l.rounded_x();
                    let z = r.rounded_x();
                    if let Some(width) = LengthU32::new(x.abs_diff(z)) {
                        blitter.blit_h(x.min(z) as u32, curr_y, width);
                    }
                    l.x += l.dx;
                    r.x += r.dx;
                    curr_y += 1;
                }
                edges[a].x = l.x;
                edges[b].x = r.x;
                if r.x < l.x {
                    backward_insert_edge_based_on_x(b, edges);
                }
            }
        } else if edges.len() <= 64 && b != 0 && edges[b].first_y <= curr_y as i32 {
            // Two arms of a join often form two disjoint intervals.
            let c = edges[b].next as usize;
            let d = edges[c].next as usize;
            if d != 0
                && edges[d].first_y <= curr_y as i32
                && edges[a].winding + edges[b].winding + edges[c].winding + edges[d].winding == 0
            {
                let next = edges[d].next as usize;
                let end = edges[a]
                    .last_y
                    .min(edges[b].last_y)
                    .min(edges[c].last_y)
                    .min(edges[d].last_y)
                    .min(edges[next].first_y - 1)
                    .min(stop_y as i32 - 1);
                if end > curr_y as i32 + 4 {
                    let ids = [a, b, c, d];
                    let mut x = ids.map(|i| edges[i].x);
                    let dx = ids.map(|i| edges[i].dx);
                    let mut rows = i64::from(end - curr_y as i32);
                    // Stop at the last ordered row before the first crossing.
                    // The normal walker advances and reorders that row.
                    for i in 0..3 {
                        if dx[i] > dx[i + 1] {
                            rows = rows.min((x[i + 1] - x[i]) / (dx[i] - dx[i + 1]));
                        }
                    }
                    let end = curr_y as i32 + rows as i32;
                    let merged = winding_mask == -1 && edges[a].winding == edges[b].winding;
                    let last: [i64; 4] = core::array::from_fn(|i| x[i] + dx[i] * rows);
                    // Linear edges ordered at both ends cannot cross inside.
                    if rows > 0 && last.is_sorted() {
                        while curr_y < end as u32 {
                            let p = x.map(|v| {
                                crate::fixed_point::fdot16::round_to_i32((v >> 28) as i32) as u32
                            });
                            if let Some(width) =
                                LengthU32::new(p[if merged { 3 } else { 1 }] - p[0])
                            {
                                blitter.blit_h(p[0], curr_y, width);
                            }
                            if !merged {
                                if let Some(width) = LengthU32::new(p[3] - p[2]) {
                                    blitter.blit_h(p[2], curr_y, width);
                                }
                            }
                            for i in 0..4 {
                                x[i] += dx[i];
                            }
                            curr_y += 1;
                        }
                        for (i, x) in [a, b, c, d].into_iter().zip(last) {
                            edges[i].x = x;
                        }
                    }
                }
            }
        }
        let mut w = 0i32;
        let mut left = 0u32;
        let mut prev_x = edges[0].x;

        let mut curr_idx = edges[0].next as usize;
        while edges[curr_idx].first_y <= curr_y as i32 {
            debug_assert!(edges[curr_idx].last_y >= curr_y as i32);

            let x = edges[curr_idx].rounded_x() as u32;

            if (w & winding_mask) == 0 {
                // we're starting interval
                left = x;
            }

            w += i32::from(edges[curr_idx].winding);

            if (w & winding_mask) == 0 {
                // we finished an interval
                if let Some(width) = LengthU32::new(x - left) {
                    blitter.blit_h(left, curr_y, width);
                }
            }

            let next_idx = edges[curr_idx].next;
            let new_x;

            if edges[curr_idx].last_y == curr_y as i32 {
                // are we done with this edge?
                match &mut edges[curr_idx] {
                    Edge::Line(_) => {
                        remove_edge(curr_idx, edges);
                    }
                    Edge::Quadratic(ref mut quad) => {
                        if quad.curve_count > 0 && quad.update() {
                            new_x = quad.line.x;

                            if new_x < prev_x {
                                // ripple current edge backwards until it is x-sorted
                                backward_insert_edge_based_on_x(curr_idx, edges);
                            } else {
                                prev_x = new_x;
                            }
                        } else {
                            remove_edge(curr_idx, edges);
                        }
                    }
                    Edge::Cubic(ref mut cubic) => {
                        if cubic.curve_count < 0 && cubic.update() {
                            debug_assert!(cubic.line.first_y == curr_y as i32 + 1);

                            new_x = cubic.line.x;

                            if new_x < prev_x {
                                // ripple current edge backwards until it is x-sorted
                                backward_insert_edge_based_on_x(curr_idx, edges);
                            } else {
                                prev_x = new_x;
                            }
                        } else {
                            remove_edge(curr_idx, edges);
                        }
                    }
                }
            } else {
                debug_assert!(edges[curr_idx].last_y > curr_y as i32);
                new_x = edges[curr_idx].x + edges[curr_idx].dx;
                edges[curr_idx].x = new_x;

                if new_x < prev_x {
                    // ripple current edge backwards until it is x-sorted
                    backward_insert_edge_based_on_x(curr_idx, edges);
                } else {
                    prev_x = new_x;
                }
            }

            curr_idx = next_idx as usize;
        }

        if (w & winding_mask) != 0 {
            // was our right-edge culled away?
            if let Some(width) = LengthU32::new(right_clip - left) {
                blitter.blit_h(left, curr_y, width);
            }
        }

        curr_y += 1;
        if curr_y >= stop_y {
            break;
        }

        // now current edge points to the first edge with a Yint larger than curr_y
        insert_new_edges(curr_idx, curr_y as i32, edges);
    }
}

#[cfg(test)]
#[test]
fn dense_band_preserves_crossings_and_limits() {
    #[derive(Default)]
    struct Spans(alloc::vec::Vec<(u32, u32, u32)>);
    impl Blitter for Spans {
        fn blit_h(&mut self, x: u32, y: u32, w: LengthU32) {
            self.0.push((x, y, w.get()));
        }
    }
    for count in [16, 128, 512, 514] {
        let mut lines = alloc::vec::Vec::new();
        for i in 0..count {
            let x = 32 + i;
            lines.push(LineEdge {
                x: i64::from(x) << 44,
                dx: i64::from(i % 7 - 3) << 42,
                first_y: 0,
                last_y: 24,
                winding: if i % 4 < 2 { 1 } else { -1 },
                ..LineEdge::default()
            });
        }
        for mask in [-1, 1] {
            let mut edges = lines.iter().cloned().map(Edge::Line).collect();
            link(&mut edges, Edge::Line);
            let mut actual = Spans::default();
            let end = dense_band(0, 25, mask, &mut edges, &mut actual);
            if count > 512 {
                assert_eq!(end, 0);
                assert!(actual.0.is_empty());
                continue;
            }
            assert_eq!(end, 24);
            let mut reference = lines.clone();
            let mut expected = Spans::default();
            for y in 0..end {
                reference.sort_by_key(|e| e.x);
                let mut w = 0;
                let mut left = 0;
                for e in &mut reference {
                    let x = e.rounded_x() as u32;
                    if w & mask == 0 {
                        left = x;
                    }
                    w += i32::from(e.winding);
                    if w & mask == 0 && x != left {
                        expected.0.push((left, y, x - left));
                    }
                    e.x += e.dx;
                }
            }
            assert_eq!(actual.0, expected.0);
            reference.sort_by_key(|e| e.x);
            let mut index = 0;
            for e in reference {
                let next = edges[index].next as usize;
                assert_eq!(edges[next].prev as usize, index);
                assert_eq!((edges[next].x, edges[next].dx), (e.x, e.dx));
                index = next;
            }
        }
    }
}

fn remove_edge<T: core::ops::DerefMut<Target = LineEdge>>(curr_idx: usize, edges: &mut [T]) {
    let prev = edges[curr_idx].prev;
    let next = edges[curr_idx].next;

    edges[prev as usize].next = next;
    edges[next as usize].prev = prev;
}

fn backward_insert_edge_based_on_x(curr_idx: usize, edges: &mut [Edge]) {
    let x = edges[curr_idx].x;
    let mut prev_idx = edges[curr_idx].prev as usize;
    while prev_idx != 0 {
        if edges[prev_idx].x > x {
            prev_idx = edges[prev_idx].prev as usize;
        } else {
            break;
        }
    }

    let next_idx = edges[prev_idx].next as usize;
    if next_idx != curr_idx {
        remove_edge(curr_idx, edges);
        insert_edge_after(curr_idx, prev_idx, edges);
    }
}

fn insert_edge_after<T: core::ops::DerefMut<Target = LineEdge>>(
    curr_idx: usize,
    after_idx: usize,
    edges: &mut [T],
) {
    edges[curr_idx].prev = after_idx as u32;
    edges[curr_idx].next = edges[after_idx].next;

    let after_next_idx = edges[after_idx].next as usize;
    edges[after_next_idx].prev = curr_idx as u32;
    edges[after_idx].next = curr_idx as u32;
}

// Start from the right side, searching backwards for the point to begin the new edge list
// insertion, marching forwards from here. The implementation could have started from the left
// of the prior insertion, and search to the right, or with some additional caching, binary
// search the starting point. More work could be done to determine optimal new edge insertion.
fn backward_insert_start<T: core::ops::DerefMut<Target = LineEdge>>(
    mut prev_idx: usize,
    x: i64,
    edges: &mut [T],
) -> usize {
    while prev_idx != 0 {
        prev_idx = edges[prev_idx].prev as usize;
        if edges[prev_idx].x <= x {
            break;
        }
    }

    prev_idx
}

fn insert_new_edges<T: core::ops::DerefMut<Target = LineEdge>>(
    mut new_idx: usize,
    curr_y: i32,
    edges: &mut [T],
) {
    if edges[new_idx].first_y != curr_y {
        return;
    }

    let prev_idx = edges[new_idx].prev as usize;
    if edges[prev_idx].x <= edges[new_idx].x {
        return;
    }

    // find first x pos to insert
    let mut start_idx = backward_insert_start(prev_idx, edges[new_idx].x, edges);
    // insert the lot, fixing up the links as we go
    loop {
        let next_idx = edges[new_idx].next as usize;
        let mut keep_edge = false;
        loop {
            let after_idx = edges[start_idx].next as usize;
            if after_idx == new_idx {
                keep_edge = true;
                break;
            }

            if edges[after_idx].x >= edges[new_idx].x {
                break;
            }

            start_idx = after_idx;
        }

        if !keep_edge {
            remove_edge(new_idx, edges);
            insert_edge_after(new_idx, start_idx, edges);
        }

        start_idx = new_idx;
        new_idx = next_idx;

        if edges[new_idx].first_y != curr_y {
            break;
        }
    }
}
