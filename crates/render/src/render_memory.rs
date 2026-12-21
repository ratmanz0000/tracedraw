//! Admission for active CPU pixel surfaces and transient rendering storage.

use std::sync::Mutex;
use tiny_skia::{IntSize, Pixmap};

// Leave ordinary canvas frames and small bands off the OS-query path.
const LARGE_SURFACE: usize = 32 << 20;
const MIN_HEADROOM: usize = 64 << 20;
const MAX_HEADROOM: usize = 512 << 20;
#[cfg(not(target_arch = "wasm32"))]
const UNKNOWN_BAND_BUDGET: usize = 64 << 20;

struct SurfaceBudget(Mutex<usize>);

static SURFACES: SurfaceBudget = SurfaceBudget(Mutex::new(0));

pub(crate) struct SurfaceReservation<'a> {
    budget: &'a SurfaceBudget,
    bytes: usize,
}

// Decoder admission and large surface reservations share one accounting
// section. Never acquire a decoder gate while holding this guard.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn surface_usage() -> std::sync::MutexGuard<'static, usize> {
    SURFACES.0.lock().unwrap_or_else(|e| e.into_inner())
}

fn unclaimed(free: usize, surfaces: usize, decoders: usize) -> usize {
    free.saturating_sub(surfaces).saturating_sub(decoders)
}

#[test]
fn both_sides_of_a_zoom_share_the_same_headroom() {
    assert_eq!(unclaimed(100, 40, 25), 35);
    assert_eq!(unclaimed(100, 40, 65), 0);
    assert_eq!(unclaimed(100, usize::MAX, 65), 0);
}

impl SurfaceBudget {
    fn decoders(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        if std::ptr::eq(self, &SURFACES) {
            return crate::image_cache::memory::building();
        }
        0
    }

    // Small surfaces skip the memory query only while their aggregate fits.
    fn small(&self, bytes: usize) -> Option<SurfaceReservation<'_>> {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let total = held.checked_add(bytes)?;
        if total >= LARGE_SURFACE {
            return None;
        }
        *held = total;
        Some(SurfaceReservation { budget: self, bytes })
    }

    fn reserve(
        &self,
        bytes: usize,
        memory: impl FnOnce() -> Option<(usize, usize, usize)>,
    ) -> Option<SurfaceReservation<'_>> {
        self.reserve_plan(memory, |_| Some(((), bytes)))
            .map(|(_, reservation)| reservation)
    }

    fn reserve_plan<T>(
        &self,
        memory: impl FnOnce() -> Option<(usize, usize, usize)>,
        plan: impl FnOnce(Option<usize>) -> Option<(T, usize)>,
    ) -> Option<(T, SurfaceReservation<'_>)> {
        // A system query may block. Serialize only the accounting, so an
        // unrelated render can finish and release its reservation meanwhile.
        let snapshot = memory();
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let available = snapshot.map(|(physical, commit, total)| {
            let headroom = (total / 16).clamp(MIN_HEADROOM, MAX_HEADROOM);
            unclaimed(physical.min(commit).saturating_sub(headroom), *held, self.decoders())
        });
        let (result, bytes) = plan(available)?;
        if available.is_some_and(|limit| bytes > limit) {
            return None;
        }
        *held = held.checked_add(bytes)?;
        Some((result, SurfaceReservation { budget: self, bytes }))
    }
}

impl Drop for SurfaceReservation<'_> {
    fn drop(&mut self) {
        if self.bytes != 0 {
            let mut held = self.budget.0.lock().unwrap_or_else(|e| e.into_inner());
            *held = held.saturating_sub(self.bytes);
        }
    }
}

/// Hold the surface's reservation for the duration of its render.
/// The OS snapshot can already include parts of another active render.
/// Counting its reservation as well is conservative until that render ends.
pub(crate) fn surface(
    width: u32,
    height: u32,
) -> Option<(Pixmap, Option<SurfaceReservation<'static>>)> {
    let reservation = reserve(surface_bytes(width, height)?)?;
    Some((allocate(width, height)?, reservation))
}

pub(crate) fn surface_bytes(width: u32, height: u32) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
}

pub(crate) fn reserve(bytes: usize) -> Option<Option<SurfaceReservation<'static>>> {
    if bytes < LARGE_SURFACE {
        if let Some(guard) = SURFACES.small(bytes) {
            return Some(Some(guard));
        }
    }
    SURFACES.reserve(bytes, crate::image_cache::system_budget_recent).map(Some)
}

/// Admit the final surface and the worst-case padded buffers for one batch.
/// The count and reservation use the same memory sample and lock.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn reserve_band_batch(
    output: usize,
    largest_band: usize,
    max_bands: usize,
) -> Option<(usize, Option<SurfaceReservation<'static>>)> {
    if largest_band == 0 || max_bands == 0 {
        return None;
    }
    if let Some(guard) = largest_band.checked_mul(max_bands)
        .and_then(|bands| output.checked_add(bands))
        .filter(|&total| total < LARGE_SURFACE)
        .and_then(|total| SURFACES.small(total))
    {
        return Some((max_bands, Some(guard)));
    }
    let (count, reservation) = SURFACES.reserve_plan(crate::image_cache::system_budget_recent, |available| {
        band_batch_plan(output, largest_band, max_bands, available)
    })?;
    Some((count, Some(reservation)))
}

#[cfg(not(target_arch = "wasm32"))]
fn band_batch_plan(
    output: usize,
    largest_band: usize,
    max_bands: usize,
    available: Option<usize>,
) -> Option<(usize, usize)> {
    let count = match available {
        Some(available) => available.checked_sub(output)?.checked_div(largest_band)?,
        None => UNKNOWN_BAND_BUDGET.checked_div(largest_band)?.max(1),
    }
    .min(max_bands);
    if count == 0 {
        return None;
    }
    Some((count, output.checked_add(largest_band.checked_mul(count)?)?))
}

/// Infallible filters already own their scratch. Charge it while in use
/// without rejecting the effect or charging idle cache capacity twice.
pub(crate) fn track_scratch(bytes: usize) -> Option<SurfaceReservation<'static>> {
    SURFACES.reserve(bytes, || None)
}

fn remaining((physical, commit, _): (usize, usize, usize)) -> Option<usize> {
    let held = SURFACES.0.lock().unwrap_or_else(|e| e.into_inner());
    Some(unclaimed(physical.min(commit), *held, SURFACES.decoders()))
}

pub(crate) fn recent_headroom() -> Option<usize> {
    remaining(crate::image_cache::system_budget_recent()?)
}

pub(crate) fn headroom() -> Option<usize> {
    remaining(crate::image_cache::system_budget()?)
}

/// The caller has already accounted for this allocation, either on its
/// own or as part of a group of surfaces which can be live together.
pub(crate) fn allocate(width: u32, height: u32) -> Option<Pixmap> {
    let size = IntSize::from_wh(width, height)?;
    let bytes = surface_bytes(width, height)?;
    let mut data = Vec::new();
    data.try_reserve_exact(bytes).ok()?;
    data.resize(bytes, 0);
    Pixmap::from_vec(data, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1 << 20;

    #[test]
    fn poisoned_accounting_still_releases_reservations() {
        let budget = SurfaceBudget(Mutex::new(0));
        let reservation = budget.small(1024).unwrap();
        let _ = std::panic::catch_unwind(|| {
            let _guard = budget.0.lock().unwrap();
            panic!("simulate an interrupted reservation");
        });
        drop(reservation);
        assert_eq!(*budget.0.lock().unwrap_or_else(|e| e.into_inner()), 0);
        assert!(budget.small(1024).is_some());
    }

    #[test]
    fn small_surfaces_share_the_threshold_and_release_without_a_snapshot() {
        let budget = SurfaceBudget(Mutex::new(0));
        let a = budget.small(20 * MIB).unwrap();
        assert!(budget.small(12 * MIB).is_none());
        let b = budget.reserve(12 * MIB, || None).unwrap();
        assert_eq!(*budget.0.lock().unwrap(), 32 * MIB);
        assert!(budget.reserve(1, || Some((96 * MIB, 96 * MIB, 1024 * MIB))).is_none());
        drop((a, b));
        assert_eq!(*budget.0.lock().unwrap(), 0);
    }

    #[test]
    fn large_surfaces_cannot_spend_the_same_headroom_twice() {
        let budget = SurfaceBudget(Mutex::new(0));
        let memory = || Some((800 * MIB, 600 * MIB, 4095 * MIB));
        let first = budget.reserve(250 * MIB, memory).expect("first surface");
        assert!(budget.reserve(125 * MIB, memory).is_none());
        drop(first);
        assert!(budget.reserve(125 * MIB, memory).is_some());
    }

    #[test]
    fn large_surfaces_leave_physical_and_commit_headroom() {
        let budget = SurfaceBudget(Mutex::new(0));
        assert!(
            budget
                .reserve(32 * MIB, || Some((96 * MIB, 400 * MIB, 2048 * MIB)))
                .is_none()
        );
        assert!(
            budget
                .reserve(32 * MIB, || Some((400 * MIB, 96 * MIB, 2048 * MIB)))
                .is_none()
        );
        assert!(
            budget
                .reserve(32 * MIB, || Some((400 * MIB, 96 * MIB, 1024 * MIB)))
                .is_some()
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_large_frame_can_use_all_available_band_workers() {
        let output = surface_bytes(12_000, 12_000).expect("output");
        let band = surface_bytes(12_000, 784).expect("padded band");
        let budget = SurfaceBudget(Mutex::new(0));
        let memory = || Some((2048 * MIB, 2048 * MIB, 2048 * MIB));
        for workers in [2, 4, 16] {
            let (count, reservation) = budget
                .reserve_plan(memory, |available| band_batch_plan(output, band, workers, available))
                .expect("the complete batch fits");
            assert_eq!(count, workers);
            assert_eq!(*budget.0.lock().expect("budget"), output + band * workers);
            drop(reservation);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn band_batches_shrink_to_fit_shared_physical_and_commit_headroom() {
        let budget = SurfaceBudget(Mutex::new(0));
        let memory = || Some((1024 * MIB, 512 * MIB, 2048 * MIB));
        let other = budget.reserve(32 * MIB, memory).expect("prior render");
        let (count, batch) = budget
            .reserve_plan(memory, |available| {
                band_batch_plan(256 * MIB, 32 * MIB, 16, available)
            })
            .expect("some workers still fit");
        assert_eq!(count, 3);
        assert_eq!(*budget.0.lock().expect("budget"), 384 * MIB);
        assert!(budget
            .reserve_plan(memory, |available| band_batch_plan(MIB, MIB, 16, available))
            .is_none());
        drop(batch);
        drop(other);
        assert_eq!(*budget.0.lock().expect("budget"), 0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn band_batches_keep_the_conservative_fallback_without_memory_info() {
        assert_eq!(band_batch_plan(256 * MIB, 35 * MIB, 16, None), Some((1, 291 * MIB)));
        assert_eq!(band_batch_plan(256 * MIB, 16 * MIB, 16, None), Some((4, 320 * MIB)));
        assert_eq!(band_batch_plan(256 * MIB, 16 * MIB, 16, Some(271 * MIB)), None);
        assert_eq!(band_batch_plan(usize::MAX, 16 * MIB, 2, None), None);
    }
}
