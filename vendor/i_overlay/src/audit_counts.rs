//! Counters are compiled out of normal builds. Read only after all workers join.
use core::sync::atomic::{AtomicUsize, Ordering};

pub(crate) static TREE: AtomicUsize = AtomicUsize::new(0);
pub(crate) static REJECT: AtomicUsize = AtomicUsize::new(0);
pub(crate) static CROSS: AtomicUsize = AtomicUsize::new(0);
pub(crate) static FRAGMENTS: AtomicUsize = AtomicUsize::new(0);
pub(crate) static X: AtomicUsize = AtomicUsize::new(0);
pub(crate) static Y: AtomicUsize = AtomicUsize::new(0);
pub(crate) static STRIP: AtomicUsize = AtomicUsize::new(0);
pub(crate) static GRID: AtomicUsize = AtomicUsize::new(0);
pub(crate) static AXIS: AtomicUsize = AtomicUsize::new(0);

/// Tree candidates, Y rejections, general intersection calls, grid fragments,
/// edges handled by X, Y, projected strips and grid, then direct axis pairs.
pub fn take() -> [usize; 9] {
    [&TREE, &REJECT, &CROSS, &FRAGMENTS, &X, &Y, &STRIP, &GRID, &AXIS].map(|c| c.swap(0, Ordering::Relaxed))
}
