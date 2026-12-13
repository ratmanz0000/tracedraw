//! Restore paint order after spatial queries. Give each layer whole words
//! so a bit position decodes directly to a shape index within that layer.
use std::ops::Range;

pub(super) fn layer_words(sizes: impl Iterator<Item = usize>) -> Vec<Range<usize>> {
    let mut end = 0;
    sizes
        .map(|len| {
            let start = end;
            end += len.div_ceil(64);
            start..end
        })
        .collect()
}

pub(super) fn sort(hits: &mut [(usize, usize)], layers: &[Range<usize>]) {
    restore(hits, layers, |p| p, |layer, i| (layer, i));
}

pub(super) fn sort_children(hits: &mut [usize], total: usize) {
    let layer = 0..total.div_ceil(64);
    restore(hits, std::slice::from_ref(&layer), |i| (0, i), |_, i| i);
}

fn restore<T: Ord + Copy>(
    hits: &mut [T],
    layers: &[Range<usize>],
    position: impl Fn(T) -> (usize, usize),
    item: impl Fn(usize, usize) -> T,
) {
    let words = layers.last().map_or(0, |layer| layer.end);
    // Small tiles and sparse views are cheaper to sort directly.
    if hits.len() < 256 || words > hits.len() || layers.len() > hits.len() {
        hits.sort_unstable();
        return;
    }
    if hits.is_sorted() {
        return;
    }
    let mut bits = vec![0u64; words];
    let unique = hits.iter().copied().map(position).all(|(layer, i)| {
        let Some(word) = layers
            .get(layer)
            .and_then(|range| bits.get_mut(range.clone()))
            .and_then(|slice| slice.get_mut(i / 64))
        else {
            return false;
        };
        let bit = 1u64 << (i % 64);
        let fresh = *word & bit == 0;
        *word |= bit;
        fresh
    });
    if !unique {
        // Keep multiplicity if a query ever combines overlapping lists.
        hits.sort_unstable();
        return;
    }
    let mut output = hits.iter_mut();
    for (layer, range) in layers.iter().enumerate() {
        let Some(slice) = bits.get(range.clone()) else {
            continue;
        };
        for (index, &word) in slice.iter().enumerate() {
            let mut remaining = word;
            while remaining != 0 {
                let Some(slot) = output.next() else { return };
                *slot = item(layer, index * 64 + remaining.trailing_zeros() as usize);
                remaining &= remaining - 1;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_layers_keep_paint_order_at_every_density() {
        let sizes = [0, 1, 63, 64, 65, 0, 1025, 8193, 0];
        let layers = layer_words(sizes.into_iter());
        let all: Vec<_> = sizes
            .iter()
            .enumerate()
            .flat_map(|(l, &n)| (0..n).map(move |i| (l, i)))
            .collect();
        for step in [1, 2, 5, 19, 37, 101] {
            let expected: Vec<_> = all.iter().copied().step_by(step).collect();
            let mut hits = expected.clone();
            hits.reverse();
            let mid = hits.len() / 2;
            hits.rotate_left(mid);
            sort(&mut hits, &layers);
            assert_eq!(hits, expected);
        }
    }

    #[test]
    fn repeated_positions_and_unexpected_indices_are_not_lost() {
        let layers = layer_words([600].into_iter());
        for extra in [(0, 17), (0, usize::MAX), (1, 0)] {
            let mut hits: Vec<_> = (0..600).rev().map(|i| (0, i)).collect();
            hits.push(extra);
            let mut expected = hits.clone();
            expected.sort_unstable();
            sort(&mut hits, &layers);
            assert_eq!(hits, expected);
        }
    }

    #[test]
    fn child_indices_match_numeric_order_for_sparse_and_dense_views() {
        for total in [500, 100_000] {
            let mut hits: Vec<_> = (0..500).rev().collect();
            sort_children(&mut hits, total);
            assert_eq!(hits, (0..500).collect::<Vec<_>>());
        }
    }
}
