use std::sync::{Arc, Weak};

type Entry<D, R> = (Weak<D>, Box<R>);

/// The two immutable snapshots can share a revision but never a texture.
pub(super) struct Layers<D, R> {
    active: Option<Entry<D, R>>,
    previous: Option<Entry<D, R>>,
}

impl<D, R> Default for Layers<D, R> {
    fn default() -> Self {
        Self {
            active: None,
            previous: None,
        }
    }
}

impl<D, R: Default> Layers<D, R> {
    pub(super) fn select(
        &mut self,
        doc: &Arc<D>,
        retain: bool,
        park: impl FnOnce(&mut R) -> bool,
    ) -> &mut R {
        if !retain {
            self.previous = None;
        }
        let key = Arc::downgrade(doc);
        if self.active.as_ref().is_some_and(|(id, _)| !id.ptr_eq(&key)) {
            let next = self.previous.take().filter(|(id, _)| id.ptr_eq(&key));
            self.previous = self
                .active
                .take()
                .and_then(|mut entry| (retain && park(&mut entry.1)).then_some(entry));
            self.active = next;
        }
        self.active
            .get_or_insert_with(|| (key, Box::default()))
            .1
            .as_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn return_reuses_only_the_same_snapshot_and_respects_pressure() {
        let a = Arc::new(1);
        let b = Arc::new(1);
        let mut cache = Layers::<_, usize>::default();
        *cache.select(&a, true, |_| true) = 7;
        assert_eq!(*cache.select(&b, true, |_| true), 0);
        assert_eq!(*cache.select(&a, true, |_| true), 7);
        cache.select(&b, false, |_| true);
        assert_eq!(*cache.select(&a, true, |_| true), 0);
        *cache.select(&a, true, |_| true) = 9;
        cache.select(&b, true, |_| false);
        assert_eq!(*cache.select(&a, true, |_| true), 0);
    }
}
