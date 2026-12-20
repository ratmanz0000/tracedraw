use super::ShapeId;
use std::cell::OnceCell;
use std::collections::VecDeque;
use std::rc::Rc;

/// Dense IDs in either stacking direction need one bit each. Keep no
/// document reference: a selection must never force a document clone.
struct Mask {
    base: u64,
    words: VecDeque<u64>,
}

impl Mask {
    fn insert(&mut self, id: ShapeId, len: usize) -> bool {
        let word = id.raw() >> 6;
        let lo = self.base.min(word);
        let hi = (self.base + self.words.len() as u64 - 1).max(word);
        // Never allocate in proportion to an untrusted, sparse file ID.
        if hi - lo >= (len / 4).max(16) as u64 {
            return false;
        }
        while self.base > lo {
            self.words.push_front(0);
            self.base -= 1;
        }
        let index = (word - lo) as usize;
        if index >= self.words.len() {
            self.words.resize(index + 1, 0);
        }
        if let Some(bits) = self.words.get_mut(index) {
            *bits |= 1 << (id.raw() & 63);
        }
        true
    }

    fn contains(&self, id: ShapeId) -> bool {
        (id.raw() >> 6)
            .checked_sub(self.base)
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| self.words.get(i))
            .is_some_and(|bits| bits & (1 << (id.raw() & 63)) != 0)
    }

    fn ordered(&self, reverse: bool) -> impl Iterator<Item = ShapeId> + '_ {
        let mut words = self.words.iter().enumerate();
        std::iter::from_fn(move || {
            if reverse {
                words.next_back()
            } else {
                words.next()
            }
        })
        .flat_map(move |(i, &word)| {
            let start = (self.base + i as u64) << 6;
            let mut bits = word;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = if reverse {
                    63 - bits.leading_zeros()
                } else {
                    bits.trailing_zeros()
                };
                bits &= !(1u64 << bit);
                Some(ShapeId(start + u64::from(bit)))
            })
        })
    }
}

/// Preserve exact stacking order. For reordered or duplicate IDs retain
/// the explicit sequence. Mutations invalidate both indexes and generation.
#[derive(Default)]
pub struct SelectionIds {
    ids: OnceCell<Vec<ShapeId>>,
    mutable: Vec<ShapeId>,
    mask: Option<Mask>,
    count: usize,
    reverse: bool,
    token: OnceCell<Rc<()>>,
}

impl SelectionIds {
    pub(super) fn has_mask(&self) -> bool {
        self.mask.is_some()
    }

    pub(super) fn reversed_mask(&self) -> Option<impl Iterator<Item = ShapeId> + '_> {
        if self.ids.get().is_some() {
            return None;
        }
        Some(self.mask.as_ref()?.ordered(!self.reverse))
    }

    pub(crate) fn generation(&self) -> &Rc<()> {
        self.token.get_or_init(|| Rc::new(()))
    }

    pub(crate) fn ordered_ids(&self) -> impl Iterator<Item = ShapeId> + '_ {
        let flat = if self.mask.is_none() {
            Some(&self.mutable)
        } else {
            self.ids.get()
        };
        flat.into_iter().flatten().copied().chain(
            self.mask
                .iter()
                .filter(move |_| flat.is_none())
                .flat_map(move |m| m.ordered(self.reverse)),
        )
    }

    fn materialize(&self) -> Vec<ShapeId> {
        let mut ids = Vec::with_capacity(self.len());
        ids.extend(self.ordered_ids());
        ids
    }

    pub fn reverse(&mut self) {
        self.token.take();
        if let Some(ids) = self.ids.get_mut() {
            ids.reverse();
        } else if self.mask.is_some() {
            self.reverse = !self.reverse;
        } else {
            self.mutable.reverse();
        }
    }

    pub fn len(&self) -> usize {
        if self.mask.is_none() {
            self.mutable.len()
        } else {
            self.count
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn single(&self) -> Option<ShapeId> {
        if self.len() == 1 {
            self.ordered_ids().next()
        } else {
            None
        }
    }

    pub fn clear(&mut self) {
        if self.mask.is_some() {
            *self = Self::default();
        } else {
            self.token.take();
            self.mutable.clear();
        }
    }

    pub fn contains(&self, id: &ShapeId) -> bool {
        self.mask
            .as_ref()
            .map_or_else(|| self.as_slice().contains(id), |m| m.contains(*id))
    }

    pub(super) fn plain(ids: Vec<ShapeId>) -> Self {
        Self {
            mutable: ids,
            ..Self::default()
        }
    }
}

impl FromIterator<ShapeId> for SelectionIds {
    fn from_iter<I: IntoIterator<Item = ShapeId>>(iter: I) -> Self {
        let mut input = iter.into_iter();
        let Some(mut last) = input.next() else {
            return Self::default();
        };
        let mut mask = Mask {
            base: last.raw() >> 6,
            words: VecDeque::from([1u64 << (last.raw() & 63)]),
        };
        let mut count = 1;
        let mut reverse = false;
        let mut explicit: Option<Vec<ShapeId>> = None;
        while let Some(id) = input.next() {
            if count == 1 {
                reverse = id < last;
            }
            if explicit.is_none() && (id == last || (id < last) != reverse) {
                explicit = Some(mask.ordered(reverse).collect());
            }
            if let Some(ids) = &mut explicit {
                ids.push(id);
            }
            count += 1;
            if !mask.insert(id, count) {
                let mut ids =
                    explicit.unwrap_or_else(|| mask.ordered(reverse).chain([id]).collect());
                ids.extend(input);
                return Self::plain(ids);
            }
            last = id;
        }
        if count < 32 {
            return Self::plain(explicit.unwrap_or_else(|| mask.ordered(reverse).collect()));
        }
        Self {
            ids: explicit.map(OnceCell::from).unwrap_or_default(),
            mask: Some(mask),
            count,
            reverse,
            ..Self::default()
        }
    }
}

impl std::ops::Deref for SelectionIds {
    type Target = Vec<ShapeId>;
    fn deref(&self) -> &Self::Target {
        if self.mask.is_none() {
            return &self.mutable;
        }
        self.ids.get_or_init(|| self.materialize())
    }
}

impl std::ops::DerefMut for SelectionIds {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.token.take();
        if self.mask.is_some() {
            let ids = self
                .ids
                .take()
                .unwrap_or_else(|| self.materialize());
            self.mutable = ids;
            self.mask = None;
        }
        &mut self.mutable
    }
}

impl std::fmt::Debug for SelectionIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.ordered_ids()).finish()
    }
}

impl<'a> IntoIterator for &'a SelectionIds {
    type Item = &'a ShapeId;
    type IntoIter = std::slice::Iter<'a, ShapeId>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T: ?Sized> PartialEq<T> for SelectionIds
where
    Vec<ShapeId>: PartialEq<T>,
{
    fn eq(&self, other: &T) -> bool {
        self.as_ref_vec().eq(other)
    }
}

impl SelectionIds {
    fn as_ref_vec(&self) -> &Vec<ShapeId> {
        self
    }
}

impl PartialEq<SelectionIds> for Vec<ShapeId> {
    fn eq(&self, other: &SelectionIds) -> bool {
        self == other.as_ref_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_layers_stay_compact_until_vec_access() {
        for reverse in [false, true] {
            let values = (0..160100).map(|i| ShapeId(if reverse { 160100 - i } else { i }));
            let mut ids: SelectionIds = values.clone().collect();
            assert!(ids.ordered_ids().eq(values));
            assert_eq!(ids.len(), 160100);
            assert!(ids.contains(&ShapeId(88)));
            assert!(!ids.contains(&ShapeId(u64::MAX)));
            assert!(ids.ids.get().is_none());
            assert!(ids.mask.as_ref().unwrap().words.len() <= 2502);
            let old = ids.generation().clone();
            ids.retain(|id| id.raw() != 88);
            assert!(!ids.contains(&ShapeId(88)));
            assert!(!Rc::ptr_eq(&old, ids.generation()));
        }
    }

    #[test]
    fn reversing_a_mask_preserves_compaction_and_invalidates_generation() {
        let mut ids: SelectionIds = (0..1001).map(ShapeId).collect();
        let old = ids.generation().clone();
        ids.reverse();
        assert!(!Rc::ptr_eq(&old, ids.generation()));
        assert!(ids.ordered_ids().eq((0..1001).rev().map(ShapeId)));
        assert!(ids.reversed_mask().unwrap().eq((0..1001).map(ShapeId)));
        assert!(ids.ids.get().is_none());
        assert_eq!(ids.as_slice().first(), Some(&ShapeId(1000)));
        ids.reverse();
        assert!(ids.ordered_ids().eq((0..1001).map(ShapeId)));
    }

    #[test]
    fn arbitrary_order_duplicates_and_sparse_ids_are_preserved() {
        let mut v: Vec<_> = (0..128).map(ShapeId).collect();
        v.swap(4, 99);
        v.push(ShapeId(7));
        let ids: SelectionIds = v.iter().copied().collect();
        assert_eq!(ids, v);
        assert!(ids.mask.is_some());
        v.push(ShapeId(u64::MAX));
        let ids: SelectionIds = v.iter().copied().collect();
        assert!(ids.mask.is_none());
        assert_eq!(ids, v);
    }
}
