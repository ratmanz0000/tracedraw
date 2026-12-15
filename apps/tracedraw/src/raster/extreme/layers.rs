pub(super) use tracedraw_render::extreme::viewport::LayerCache as Layers;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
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
