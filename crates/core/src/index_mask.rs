//! Membership for bounded, zero-based indices. Never size a bitmap by the
//! largest index supplied by a document.
use std::collections::HashSet;

const SMALL: usize = 32;

#[derive(Clone, Debug)]
pub struct IndexMask(Storage);

#[derive(Clone, Debug)]
enum Storage {
    Small(Vec<usize>),
    Sparse(HashSet<usize>),
    Dense(Vec<u64>),
    All(usize),
}

impl IndexMask {
    /// Build a mask and report each valid index once, in its original order.
    pub fn build(limit: usize, indices: &[usize], mut first: impl FnMut(usize)) -> Self {
        let words = limit.div_ceil(64);
        let mut storage = if indices.len() <= SMALL {
            Storage::Small(Vec::with_capacity(indices.len()))
        } else if words <= std::mem::size_of_val(indices) / std::mem::size_of::<u64>() {
            Storage::Dense(vec![0; words])
        } else {
            Storage::Sparse(HashSet::new())
        };
        let mut count = 0;
        for &i in indices {
            if i >= limit {
                continue;
            }
            let fresh = match &mut storage {
                Storage::Small(v) => {
                    if v.contains(&i) {
                        continue;
                    }
                    v.push(i);
                    true
                }
                Storage::Sparse(set) => set.insert(i),
                Storage::Dense(bits) => {
                    let Some(word) = bits.get_mut(i / 64) else {
                        continue;
                    };
                    let bit = 1u64 << (i % 64);
                    let fresh = *word & bit == 0;
                    *word |= bit;
                    fresh
                }
                Storage::All(_) => false,
            };
            if fresh {
                first(i);
                count += 1;
                if count == limit {
                    return Self(Storage::All(limit));
                }
            }
        }
        Self(storage)
    }

    pub fn contains(&self, i: usize) -> bool {
        match &self.0 {
            Storage::Small(v) => v.contains(&i),
            Storage::Sparse(set) => set.contains(&i),
            Storage::Dense(bits) => bits
                .get(i / 64)
                .is_some_and(|w| w & (1u64 << (i % 64)) != 0),
            Storage::All(limit) => i < *limit,
        }
    }

    /// Borrow short lists for one-off operations without allocating.
    pub fn lookup(limit: usize, indices: &[usize]) -> impl Fn(usize) -> bool + '_ {
        let mask = (indices.len() > SMALL).then(|| Self::build(limit, indices, |_| {}));
        move |i| {
            i < limit
                && mask
                    .as_ref()
                    .map_or_else(|| indices.contains(&i), |m| m.contains(i))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_preserve_order_and_ignore_duplicates_and_out_of_range_indices() {
        for (limit, n) in [(100, 5), (127, 80), (80, 80), (usize::MAX, 80)] {
            let mut keys: Vec<_> = (0..n).rev().collect();
            keys.extend([0, 1, usize::MAX]);
            let mut ordered = Vec::new();
            let mask = IndexMask::build(limit, &keys, |i| ordered.push(i));
            assert_eq!(ordered, (0..n).rev().collect::<Vec<_>>());
            let lookup = IndexMask::lookup(limit, &keys);
            for i in (0..140).chain([usize::MAX]) {
                assert_eq!(mask.contains(i), i < n);
                assert_eq!(lookup(i), i < n);
            }
        }
    }
}
