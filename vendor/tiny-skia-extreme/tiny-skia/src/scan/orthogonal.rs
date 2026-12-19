//! Sweep orthogonal contours with binary coverage. AA requires integral edges.
use crate::blitter::Blitter;
use crate::edge_builder::{edge_iter, PathEdge};
use crate::geom::ScreenIntRect;
use crate::{FillRule, LengthU32, Path};
use alloc::{vec, vec::Vec};

pub(super) fn fill(
    path: &Path,
    rule: FillRule,
    clip: &ScreenIntRect,
    out: &mut dyn Blitter,
    aa: bool,
) -> bool {
    if path.points().len() < 32 {
        return false;
    }
    let b = path.bounds();
    if b.left() < clip.x() as f32
        || b.top() < clip.y() as f32
        || b.right() > clip.right().min(8191) as f32
        || b.bottom() > clip.bottom().min(8191) as f32
    {
        return false;
    }
    // For binary coverage the 26.6 scanner rounds at the pixel center.
    // Truncate before adding the bias, including just below a half tie.
    let grid = |v: f32| (((v * 64.0) as u32 + 32) >> 6) as u16;
    let aligned = |v: f32| v == grid(v) as f32;
    // Avoid scanning a large mostly empty bitset for sparse geometry.
    if (grid(b.right()) - grid(b.left())) as usize / 32 > path.points().len() {
        return false;
    }
    // Check implicit closing lines too. Reject before allocating on mixed paths.
    for edge in edge_iter(path) {
        let PathEdge::LineTo(a, b) = edge else {
            return false;
        };
        if (a.x != b.x && a.y != b.y) || (aa && (!aligned(a.x) || !aligned(a.y))) {
            return false;
        }
    }
    // At each vertical edge add the signed crossing at its start
    // and cancel it at its end. Coincident crossings share a counter.
    let offset = grid(b.left());
    let mut events = Vec::with_capacity(path.points().len());
    for edge in edge_iter(path) {
        if let PathEdge::LineTo(a, b) = edge {
            if a.y != b.y {
                events.push((grid(a.y), grid(a.x) - offset, 1i16));
                events.push((grid(b.y), grid(a.x) - offset, -1i16));
            }
        }
    }
    events.sort_unstable_by_key(|e| e.0);
    let mut delta = vec![0i32; (grid(b.right()) - offset) as usize + 1];
    let mut active = vec![0u64; delta.len().div_ceil(64)];
    let mask = match rule {
        FillRule::EvenOdd => 1,
        FillRule::Winding => -1,
    };
    let mut i = 0;
    while i < events.len() {
        let y = events[i].0;
        while i < events.len() && events[i].0 == y {
            let (_, x, d) = events[i];
            let x = x as usize;
            delta[x] += i32::from(d);
            let bit = 1u64 << (x % 64);
            if delta[x] == 0 {
                active[x / 64] &= !bit;
            } else {
                active[x / 64] |= bit;
            }
            i += 1;
        }
        let Some(next) = events.get(i) else { break };
        for row in y..next.0 {
            let mut winding = 0;
            let mut left = 0;
            for (block, &bits) in active.iter().enumerate() {
                let mut bits = bits;
                while bits != 0 {
                    let x = block * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if winding & mask == 0 {
                        left = x;
                    }
                    winding += delta[x];
                    if winding & mask == 0 {
                        if let Some(width) = LengthU32::new((x - left) as u32) {
                            out.blit_h(left as u32 + offset as u32, row as u32, width);
                        }
                    }
                }
            }
        }
    }
    true
}
