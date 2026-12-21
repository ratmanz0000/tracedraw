//! Optional, thread-local timing for the worker that produces each strip.

use std::{cell::Cell, time::Instant};

#[derive(Clone, Copy, Default)]
pub(crate) struct Sample {
    pub(crate) bitmap_us: u128,
    pub(crate) decode_us: u128,
    pub(crate) mip_us: u128,
    pub(crate) wait_us: u128,
    pub(crate) tile_us: u128,
    pub(crate) tile_open_us: u128,
    pub(crate) tile_rows_us: u128,
    pub(crate) tile_lock_us: u128,
    pub(crate) tile_join_us: u128,
    pub(crate) tile_read_us: u128,
    pub(crate) tile_inflate_us: u128,
    pub(crate) tile_mip_us: u128,
    pub(crate) tile_build_us: u128,
    pub(crate) hits: u32,
    pub(crate) surface_us: u128,
    pub(crate) live_us: u128,
    pub(crate) composite_us: u128,
    pub(crate) blur_us: u128,
    slowest: Option<(super::ShapeId, u64)>,
    pub(crate) object_count: [u32; 6],
    pub(crate) object_ns: [u64; 6],
}

thread_local! {
    static CURRENT: Cell<Option<Sample>> = const { Cell::new(None) };
}

pub(crate) fn sample() -> Option<Sample> {
    CURRENT.get()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn joined_tile(started: Instant) {
    if let Some(mut sample) = CURRENT.get() {
        sample.tile_join_us += started.elapsed().as_micros();
        CURRENT.set(Some(sample));
    }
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
    #[cfg(all(feature = "vello-draft", not(target_arch = "wasm32")))]
    let result = {
        let (value, paths) = tracedraw_core::live::contour_profile::measure(run);
        log::info!(target: "tracedraw::edge_trace",
            "contour cache prepared={} shared={} rebuilt={} fit_us={}",
            paths.prepared_hits, paths.shared_hits, paths.recalculated, paths.calculation.as_micros());
        value
    };
    #[cfg(not(all(feature = "vello-draft", not(target_arch = "wasm32"))))]
    let result = run();
    let sample = CURRENT.get().unwrap_or_default();
    drop(restore);
    (result, sample)
}

// Phase timings are inclusive subsets of object time, not additional work.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn phases(sample: &Sample, row: Option<u32>) {
    if sample.tile_us != 0 {
        // Open includes admission locks and waiting for a previous build.
        // Mip time includes child reads. Mapped faults occur during inflate.
        log::info!(target: "tracedraw::edge_trace",
            "tile phases row={row:?} open_us={} rows_wait_us={} lock_us={} slot_wait_us={} read_us={} inflate_us={} mip_us={} build_wait_us={}",
            sample.tile_open_us, sample.tile_rows_us, sample.tile_lock_us,
            sample.tile_join_us, sample.tile_read_us, sample.tile_inflate_us,
            sample.tile_mip_us, sample.tile_build_us);
    }
    log::info!(target: "tracedraw::edge_trace",
        "zoom phases row={row:?} surface_us={} live_us={} box_blur_us={} composite_us={} slowest_id_us={:?}",
        sample.surface_us, sample.live_us, sample.blur_us, sample.composite_us,
        sample.slowest.map(|(id, ns)| (id, ns / 1000)));
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn whole<T>(enabled: bool, run: impl FnOnce() -> T) -> T {
    if !enabled {
        return run();
    }
    let (result, s) = measure(true, run);
    phases(&s, None);
    log::info!(target: "tracedraw::edge_trace",
        "zoom whole details bitmap_us={} decode_us={} mip_us={} cache_wait_us={} tile_us={} hits={} classes=effects,shadow,text,stroke,solid,other count={:?} elapsed_us={:?}",
        s.bitmap_us, s.decode_us, s.mip_us, s.wait_us, s.tile_us, s.hits,
        s.object_count, s.object_ns.map(|ns| ns / 1000));
    result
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
        let ns = start.elapsed().as_nanos() as u64;
        sample.object_ns[class] += ns;
        if sample.slowest.is_none_or(|(_, previous)| ns > previous) {
            sample.slowest = Some((shape.id, ns));
        }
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
    assert_eq!(profile.slowest.map(|(id, _)| id), Some(shape.id));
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
fn tile_phase_accounting_survives_nested_timers() {
    let (_, s) = measure(true, || timed(|p| &mut p.tile_us, || {
        timed(|p| &mut p.tile_mip_us, hit)
    }));
    assert_eq!(s.hits, 1);
    assert!(s.tile_us >= s.tile_mip_us);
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
