//! Space available to the current user on the scratch volume.
use super::{Entry, MAX_STORES};
use std::collections::HashSet;

const MIB: u64 = 1 << 20;
const CHECK_INTERVAL: u64 = 32 * MIB;

#[cfg(windows)]
pub(super) fn free_bytes() -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            path: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let dir = std::env::temp_dir();
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // SAFETY: path is terminated and live, available is writable, the
    // other two output pointers are optional. Respect the caller's quota.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(unix)]
pub(super) fn free_bytes() -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::env::temp_dir();
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is terminated and statvfs initializes stat on success.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs succeeded above. Field widths vary across Unix targets.
    let stat = unsafe { stat.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    let (blocks, fragment, block) = (
        stat.f_bavail as u64,
        stat.f_frsize as u64,
        stat.f_bsize as u64,
    );
    Some(blocks.saturating_mul(if fragment == 0 { block } else { fragment }))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn free_bytes() -> Option<u64> {
    None
}

pub(super) struct Budget {
    pub limit: u64,
    pub files: usize,
    pub held: u64,
    pub scratch: u64,
    pub floor: u64,
}

impl Budget {
    fn calculate(held: u64, demand: u64, sources: usize, scratch: u64, free: u64) -> Self {
        // The OS already deducted our live files. Add them back once so
        // the limit does not shrink on every successive admission.
        let reclaimable = free.saturating_add(held);
        let floor = (reclaimable / 10).clamp(256 * MIB, 2 * 1024 * MIB);
        let spare = reclaimable.saturating_sub(floor);
        let limit = demand.saturating_add(scratch).min(spare - spare / 4);
        // Leave room for a finer replacement before removing old levels.
        let files = sources.saturating_mul(2).clamp(MAX_STORES, 128);
        Self {
            limit,
            files,
            held,
            scratch,
            floor,
        }
    }

    pub fn measure(
        entries: &[Entry],
        source: &tracedraw_core::SharedBytes,
        width: u32,
        height: u32,
        incoming: u64,
        free: u64,
    ) -> Option<Self> {
        let mut held = 0u64;
        let mut demand = incoming;
        let mut sources = HashSet::from([source.buffer_id()]);
        for (png, _, store) in entries.iter().filter(|e| e.2.finer.is_none()) {
            sources.insert(png.buffer_id());
            held = held.saturating_add(store.index.lock().ok()?.disk_bytes);
            demand = demand.saturating_add(store.width as u64 * store.height as u64 * 4);
        }
        // Adam7 spools the even rows in six files before reducing them.
        let scratch = if source.get(28) == Some(&1) {
            u64::from(width) * u64::from(height.div_ceil(2)) * 4
        } else {
            0
        };
        let budget = Self::calculate(held, demand, sources.len(), scratch, free);
        log::trace!(target:"tracedraw::tile_cache",
            "disk sources={} demand={demand} held={held} scratch={scratch} limit={} files={}",
            sources.len(),budget.limit,budget.files);
        Some(budget)
    }
}

pub(super) struct Guard {
    floor: u64,
    remaining: u64,
}

impl Guard {
    pub fn new(floor: u64) -> Self {
        Self {
            floor,
            remaining: 0,
        }
    }
    pub fn before_write(&mut self, bytes: usize) -> Option<()> {
        if self.floor == 0 {
            return Some(());
        }
        let bytes = bytes as u64;
        if self.remaining < bytes {
            self.remaining = free_bytes()?.saturating_sub(self.floor).min(CHECK_INTERVAL);
        }
        self.remaining = self.remaining.checked_sub(bytes)?;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn small_sources_and_interlace_staging_do_not_request_the_entire_volume() {
        let small = Budget::calculate(0, 4 * MIB, 1, 0, 64 << 30);
        assert_eq!(small.limit, 4 * MIB);
        let staged = Budget::calculate(0, 4 * MIB, 1, 8 * MIB, 64 << 30);
        assert_eq!(staged.limit - staged.scratch, small.limit);
        assert_eq!(
            Budget::calculate(0, u64::MAX, usize::MAX, 1, u64::MAX).files,
            128
        );
    }

    #[test]
    fn cold_disk_budget_includes_mips_and_excludes_interlace_scratch() {
        let plan = raster_cache_extreme::PyramidPlan::new(12000, 12000, 2, 512 << 20);
        let root = 576_000_000;
        for scratch in [0, root / 2] {
            let budget = Budget::calculate(0, plan.demand(root), 1, scratch, 8 << 30);
            assert_eq!(plan.admitted(budget.limit - scratch, 0, root, budget.files - 1), 2);
        }
    }

    #[test]
    fn capacity_tracks_sources_and_counts_resident_files_once() {
        let gib = 1024 * MIB;
        let cold = Budget::calculate(0, 6 * gib, 20, 0, 12 * gib);
        let warm = Budget::calculate(3 * gib, 6 * gib, 20, 0, 9 * gib);
        assert_eq!(cold.limit, 6 * gib);
        assert_eq!(cold.limit, warm.limit);
        assert!(warm.files > MAX_STORES);
        let low = Budget::calculate(0, 6 * gib, 1, 100 * MIB, 500 * MIB);
        assert!(low.limit < 244 * MIB);
        assert_eq!(Budget::calculate(0, gib, 1, 0, 128 * MIB).limit, 0);
    }
}
