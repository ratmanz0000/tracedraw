//! Shared CPU slots for desktop band and tile rendering.

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Condvar, Mutex, OnceLock,
};
use std::time::Duration;

static SLOTS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

pub(super) fn limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(1, |n| n.get());
        #[cfg(windows)]
        let logical = windows_physical_cores().map_or(logical, |physical| logical.min(physical));
        logical.clamp(1, 16)
    })
}

// Advisory snapshot only. Admission below still enforces the hard limit.
pub(super) fn available() -> usize {
    SLOTS.0.lock().map_or(1, |held| limit().saturating_sub(*held).max(1))
}

pub(super) struct Slots(usize);

impl Slots {
    pub(super) fn count(&self) -> usize {
        self.0
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        if let Ok(mut held) = SLOTS.0.lock() {
            *held -= self.0;
            SLOTS.1.notify_all();
        }
    }
}

pub(super) fn admit(wanted: usize, cancel: Option<&AtomicBool>) -> Option<Slots> {
    if wanted == 0 {
        return None;
    }
    let mut held = SLOTS.0.lock().ok()?;
    loop {
        if super::is_cancelled(cancel) {
            return None;
        }
        let count = wanted.min(limit().saturating_sub(*held));
        if count > 0 {
            *held += count;
            return Some(Slots(count));
        }
        held = SLOTS.1.wait_timeout(held, Duration::from_millis(5)).ok()?.0;
    }
}

/// Borrow spare slots for nested work without waiting for the caller's own slot.
pub(super) fn try_admit(wanted: usize) -> Option<Slots> {
    if wanted == 0 {
        return None;
    }
    let mut held = SLOTS.0.try_lock().ok()?;
    let count = wanted.min(limit().saturating_sub(*held));
    if count == 0 {
        return None;
    }
    *held += count;
    Some(Slots(count))
}

#[derive(Clone, Copy)]
pub(super) enum Start {
    Near([u32; 2]),
    Parallel,
    FirstInline,
}

fn run_inline<T>(
    jobs: std::ops::Range<usize>,
    cancel: &AtomicBool,
    paint: &impl Fn(usize) -> Option<T>,
    ready: &mut impl FnMut(T) -> Option<()>,
) -> Option<()> {
    for i in jobs {
        if super::is_cancelled(Some(cancel)) {
            return None;
        }
        let painted = paint(i)?;
        if super::is_cancelled(Some(cancel)) {
            return None;
        }
        ready(painted)?;
    }
    Some(())
}

/// Workers claim the next index. Only the calling thread delivers results.
pub(super) fn run<T: Send>(
    jobs: usize,
    workers: usize,
    start: Start,
    cancel: &AtomicBool,
    paint: impl Fn(usize) -> Option<T> + Sync,
    mut ready: impl FnMut(T) -> Option<()>,
) -> Option<()> {
    if jobs == 0 {
        return Some(());
    }
    let slots = admit(workers.min(jobs), Some(cancel))?;
    let inline_jobs = if slots.count() == 1 {
        jobs
    } else {
        usize::from(matches!(start, Start::FirstInline))
    };
    run_inline(0..inline_jobs, cancel, &paint, &mut ready)?;
    if inline_jobs == jobs {
        return Some(());
    }
    if super::is_cancelled(Some(cancel)) {
        return None;
    }
    let next = AtomicUsize::new(inline_jobs);
    let failed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let mut started = false;
        for _ in 0..slots.count() {
            let (next, failed, paint, tx) = (&next, &failed, &paint, tx.clone());
            started |= std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    while !super::is_cancelled(Some(cancel)) && !failed.load(Ordering::Relaxed) {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= jobs {
                            break;
                        }
                        let Some(value) = paint(index) else {
                            failed.store(true, Ordering::Relaxed);
                            break;
                        };
                        if super::is_cancelled(Some(cancel)) || tx.send(value).is_err() {
                            break;
                        }
                    }
                })
                .is_ok();
        }
        drop(tx);
        if !started {
            return run_inline(inline_jobs..jobs, cancel, &paint, &mut ready);
        }
        let mut delivered = inline_jobs;
        for value in &rx {
            if super::is_cancelled(Some(cancel))
                || failed.load(Ordering::Relaxed)
                || ready(value).is_none()
            {
                failed.store(true, Ordering::Relaxed);
                break;
            }
            delivered += 1;
        }
        drop(rx);
        (delivered == jobs && !super::is_cancelled(Some(cancel))).then_some(())
    })
}

#[cfg(windows)]
fn windows_physical_cores() -> Option<usize> {
    use std::{collections::BTreeSet, ffi::c_void, ptr};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetActiveProcessorGroupCount() -> u16;
        fn GetProcessAffinityMask(
            process: *mut c_void,
            mask: *mut usize,
            system: *mut usize,
        ) -> i32;
        fn GetSystemCpuSetInformation(
            info: *mut c_void,
            bytes: u32,
            needed: *mut u32,
            process: *mut c_void,
            flags: u32,
        ) -> i32;
    }

    // GetSystemCpuSetInformation returns variable-size Windows records.
    let process = unsafe { GetCurrentProcess() };
    let mut size = 0;
    unsafe { GetSystemCpuSetInformation(ptr::null_mut(), 0, &mut size, process, 0) };
    if !(20..=1_048_576).contains(&size) {
        return None;
    }
    let mut storage = vec![0u64; (size as usize).div_ceil(8)];
    if unsafe {
        GetSystemCpuSetInformation(storage.as_mut_ptr().cast(), size, &mut size, process, 0)
    } == 0
    {
        return None;
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), storage.len() * 8) };
    let mut bytes = bytes.get(..size as usize)?;
    let mut mask = 0;
    let mut system = 0;
    let mask = (unsafe { GetActiveProcessorGroupCount() } == 1
        && unsafe { GetProcessAffinityMask(process, &mut mask, &mut system) } != 0)
        .then_some(mask);
    let mut cores = BTreeSet::new();
    while !bytes.is_empty() {
        let len = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        if len < 8 {
            return None;
        }
        let entry = bytes.get(..len)?;
        bytes = bytes.get(len..)?;
        if entry.get(4..8)? != [0; 4] {
            continue;
        }
        let group = u16::from_le_bytes(entry.get(12..14)?.try_into().ok()?);
        let logical = u32::from(*entry.get(14)?);
        let core = *entry.get(15)?;
        let flags = *entry.get(19)?;
        let allocated_elsewhere = flags & 0b110 == 0b010;
        if !allocated_elsewhere
            && mask.is_none_or(|m| m.checked_shr(logical).is_some_and(|bit| bit & 1 != 0))
        {
            cores.insert((group, core));
        }
    }
    (!cores.is_empty()).then_some(cores.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_rows_run_inline_when_the_queue_is_busy_and_stop_on_cancel() {
        let _busy = SLOTS.0.lock().expect("healthy work queue");
        let mut pixmap = tiny_skia::Pixmap::new(4, 96).expect("pixel rows");
        let caller = std::thread::current().id();
        let cancel = AtomicBool::new(false);
        let result = crate::for_rows(pixmap.pixels_mut(), 4, Some(&cancel), &|y, line| {
            assert_eq!(std::thread::current().id(), caller);
            assert!(y < 12);
            line.fill(tiny_skia::ColorU8::from_rgba(y as u8 + 1, 0, 0, 255).premultiply());
            if y == 11 {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        assert!(result.is_none());
        assert_eq!(pixmap.pixel(3, 11).expect("painted row").red(), 12);
        assert_eq!(pixmap.pixel(0, 12).expect("unpainted row").alpha(), 0);
    }

    #[test]
    fn delivers_each_job_once_and_stops_publishing_on_cancel() {
        let cancel = AtomicBool::new(false);
        let mut seen = Vec::new();
        run(12, 2, Start::Parallel, &cancel, Some, |index| {
            seen.push(index);
            Some(())
        })
        .expect("complete queue");
        seen.sort_unstable();
        assert_eq!(seen, (0..12).collect::<Vec<_>>());

        let mut delivered = 0;
        assert!(run(12, 2, Start::Parallel, &cancel, Some, |_| {
            delivered += 1;
            cancel.store(true, Ordering::Relaxed);
            Some(())
        })
        .is_none());
        assert_eq!(delivered, 1);
    }

    #[test]
    fn publishes_first_inline_before_starting_remaining_jobs() {
        let cancel = AtomicBool::new(false);
        let first_published = AtomicBool::new(false);
        let caller = std::thread::current().id();
        let mut seen = Vec::new();
        run(
            12,
            2,
            Start::FirstInline,
            &cancel,
            |index| {
                if index == 0 {
                    assert_eq!(std::thread::current().id(), caller);
                } else {
                    assert!(first_published.load(Ordering::Relaxed));
                }
                Some(index)
            },
            |index| {
                if index == 0 {
                    assert!(seen.is_empty());
                    first_published.store(true, Ordering::Relaxed);
                }
                seen.push(index);
                Some(())
            },
        )
        .expect("complete hybrid queue");
        seen.sort_unstable();
        assert_eq!(seen, (0..12).collect::<Vec<_>>());

        assert!(run(
            12,
            2,
            Start::FirstInline,
            &cancel,
            |index| {
                assert_eq!(index, 0);
                Some(index)
            },
            |_| {
                cancel.store(true, Ordering::Relaxed);
                Some(())
            }
        )
        .is_none());
    }
}
