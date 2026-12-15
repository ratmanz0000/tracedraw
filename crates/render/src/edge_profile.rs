//! Optional, thread-local timing for the worker that produces each strip.

use std::{cell::Cell, time::Instant};

#[derive(Clone, Copy, Default)]
pub(crate) struct Sample {
    pub(crate) bitmap_us: u128,
    pub(crate) decode_us: u128,
    pub(crate) mip_us: u128,
    pub(crate) wait_us: u128,
    pub(crate) tile_us: u128,
    pub(crate) hits: u32,
    pub(crate) object_count: [u32; 6],
    pub(crate) object_ns: [u64; 6],
}

thread_local! {
    static CURRENT: Cell<Option<Sample>> = const { Cell::new(None) };
}

pub(crate) fn sample() -> Option<Sample> {
    CURRENT.get()
}

pub(crate) fn hit() {
    if let Some(mut sample) = CURRENT.get() {
        sample.hits += 1;
        CURRENT.set(Some(sample));
    }
}

pub(crate) fn measure<T>(enabled: bool, run: impl FnOnce() -> T) -> (T, Sample) {
    if !enabled {
        return (run(), Sample::default());
    }
    struct Restore(Option<Sample>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.set(self.0);
        }
    }
    let restore = Restore(CURRENT.replace(Some(Sample::default())));
    let result = run();
    let sample = CURRENT.get().unwrap_or_default();
    drop(restore);
    (result, sample)
}

/// Attribute each top-level candidate once, including all nested draws.
/// Sum nanoseconds before conversion so sub-microsecond shapes still count.
#[inline]
pub(crate) fn object(shape: &super::Shape, draw: impl FnOnce()) {
    if cfg!(target_arch = "wasm32") || CURRENT.with(|c| c.get().is_none()) {
        return draw();
    }
    let class = if !shape.effects.is_empty() {
        0
    } else if shape.shadow.is_some() {
        1
    } else if matches!(shape.kind, super::ShapeKind::Text { .. }) {
        2
    } else if shape.stroke.is_some() {
        3
    } else if matches!(shape.fill, super::Fill::Solid(_)) {
        4
    } else {
        5
    };
    let start = Instant::now();
    draw();
    if let Some(mut sample) = CURRENT.get() {
        sample.object_count[class] += 1;
        sample.object_ns[class] += start.elapsed().as_nanos() as u64;
        CURRENT.set(Some(sample));
    }
}

#[test]
fn object_accounting_preserves_nested_counters() {
    let shape = super::Shape::new(super::ShapeId(1), super::ShapeKind::Ellipse {
        rect: super::Rect::new(0., 0., 1., 1.), arc: None,
    });
    let (_, profile) = measure(true, || object(&shape, hit));
    assert_eq!(profile.hits, 1);
    assert_eq!(profile.object_count.iter().sum::<u32>(), 1);
}

pub(crate) fn timed<T>(field: fn(&mut Sample) -> &mut u128, run: impl FnOnce() -> T) -> T {
    if cfg!(target_arch = "wasm32") || CURRENT.get().is_none() {
        return run();
    }
    let start = Instant::now();
    let value = run();
    if let Some(mut sample) = CURRENT.get() {
        *field(&mut sample) += start.elapsed().as_micros();
        CURRENT.set(Some(sample));
    }
    value
}

#[test]
fn measurements_restore_the_parent_scope() {
    assert!(sample().is_none());
    let (value, outer) = measure(true, || {
        let (value, inner) = measure(true, || {
            CURRENT.set(Some(Sample { decode_us: 17, ..Sample::default() }));
            42
        });
        assert_eq!(inner.decode_us, 17);
        value
    });
    assert_eq!(value, 42);
    assert_eq!(outer.decode_us, 0);
    assert!(sample().is_none());
}
