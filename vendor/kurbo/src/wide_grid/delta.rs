//! Sparse updates to borrowed bounds. Queries read the overlay directly.
//! Only callers asking for a contiguous slice need a complete snapshot.
use crate::Rect;
use alloc::{collections::BTreeMap, vec::Vec};
use std::sync::OnceLock;

#[derive(Default)]
pub(super) struct Delta {
    dirty: Vec<u64>,
    edits: BTreeMap<usize, Rect>,
    snapshot: OnceLock<Vec<Rect>>,
}
impl Delta {
    #[inline]
    pub(super) fn get(&self, base: &[Rect], id: usize) -> Rect {
        if self
            .dirty
            .get(id / 64)
            .is_some_and(|bits| bits & (1 << (id % 64)) != 0)
        {
            if let Some(&rect) = self.edits.get(&id) {
                return rect;
            }
        }
        base[id]
    }
    pub(super) fn contiguous<'a>(&'a self, base: &'a [Rect]) -> &'a [Rect] {
        if self.edits.is_empty() {
            return base;
        }
        self.snapshot.get_or_init(|| {
            let mut copy = base.to_vec();
            for (&id, &r) in &self.edits {
                copy[id] = r;
            }
            copy
        })
    }
    // Reuse a snapshot after bounds() rather than copying it again.
    pub(super) fn take(&mut self) -> Option<Vec<Rect>> {
        let v = self.snapshot.take()?;
        *self = Self::default();
        Some(v)
    }
    pub(super) fn set(&mut self, base: &[Rect], id: usize, r: Rect) -> Option<Vec<Rect>> {
        if self.dirty.is_empty() {
            self.dirty.resize(base.len().div_ceil(64), 0);
        }
        let mask = 1u64 << (id % 64);
        if r == base[id] {
            self.dirty[id / 64] &= !mask;
            self.edits.remove(&id);
        } else {
            self.dirty[id / 64] |= mask;
            self.edits.insert(id, r);
        }
        // Cap tree overhead on dense edits and switch to owned storage.
        if self.edits.len() >= (base.len() / 8).max(256) {
            self.contiguous(base);
            return self.take();
        }
        None
    }
    #[cfg(test)]
    pub(super) fn state(&self) -> (usize, bool) {
        (self.edits.len(), self.snapshot.get().is_some())
    }
}
