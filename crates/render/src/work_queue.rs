//! Shared CPU slots for desktop band and tile rendering.

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Condvar, Mutex, OnceLock,
};
use std::time::Duration;

static SLOTS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

// Share a bounded worker set across successive frames. Admission remains
// outside the pool, so a waiting render never occupies a worker slot.
#[cfg(all(feature = "vello-draft", target_os = "windows"))]
pub(super) fn pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        if limit() < 2
            || std::env::var_os("TRACEDRAW_RASTER_POOL").as_deref()
                != Some(std::ffi::OsStr::new("1"))
        {
            return None;
        }
        rayon::ThreadPoolBuilder::new()
            .num_threads(limit())
            .thread_name(|n| format!("raster-{n}"))
            .build()
            .ok()
    })
    .as_ref()
    .filter(|p| p.current_thread_index().is_none())
}

pub(super) fn batch<F: FnOnce() -> Option<()> + Send>(tasks: Vec<F>) -> Option<()> {
    #[cfg(all(feature = "vello-draft", target_os = "windows"))]
    if rayon::current_thread_index().is_some() {
        for task in tasks { task()?; }
        return Some(());
    }
    #[cfg(all(feature = "vello-draft", target_os = "windows"))]
    if let Some(pool) = pool() {
        let ok = AtomicBool::new(true);
        let success = &ok;
        pool.in_place_scope(|scope| {
            for task in tasks {
                scope.spawn(move |_| {
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(task))
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        success.store(false, Ordering::Relaxed);
                    }
                });
            }
        });
        return ok.load(Ordering::Relaxed).then_some(());
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = tasks
            .into_iter()
            .map(|task| tracedraw_core::workers::spawn_scoped(scope, task))
            .collect();
        let mut success = true;
        for handle in handles {
            success &= handle.join().ok().flatten().is_some();
        }
        success.then_some(())
    })
}

pub(super) fn limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(1, |n| n.get());
        #[cfg(windows)]
        let logical = windows_physical_cores().map_or(logical, |physical| logical.min(physical));
        logical.clamp(1, 16)
    })
}

pub(super) struct Slots(usize);

impl Slots {
    pub(super) fn count(&self) -> usize {
        self.0
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        let mut held = SLOTS.0.lock().unwrap_or_else(|e| e.into_inner());
        *held = held.saturating_sub(self.0);
        SLOTS.1.notify_all();
    }
}

pub(super) fn admit(wanted: usize, cancel: Option<&AtomicBool>) -> Option<Slots> {
    if wanted == 0 {
        return None;
    }
    let mut held = SLOTS.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if super::is_cancelled(cancel) {
            return None;
        }
        let count = wanted.min(limit().saturating_sub(*held));
        if count > 0 {
            *held += count;
            return Some(Slots(count));
        }
        held = SLOTS.1.wait_timeout(held, Duration::from_millis(5)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// Borrow spare slots for nested work without waiting for the caller's own slot.
pub(super) fn try_admit(wanted: usize) -> Option<Slots> {
    if wanted == 0 {
        return None;
    }
    let mut held = match SLOTS.0.try_lock() {
        Ok(held) => held,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    let count = wanted.min(limit().saturating_sub(*held));
    if count == 0 {
        return None;
    }
    *held += count;
    Some(Slots(count))
}

#[derive(Clone, Copy)]
pub(super) enum Start {
    Parallel,
    FirstInline,
    /// Render job zero on the caller while the other slots claim later tiles.
    FirstConcurrent,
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
    #[cfg(all(feature = "vello-draft", target_os = "windows"))]
    if rayon::current_thread_index().is_some() {
        return run_inline(0..jobs, cancel, &paint, &mut ready);
    }
    let slots = admit(workers.min(jobs), Some(cancel))?;
    let inline_jobs = if slots.count() == 1 {
        jobs
    } else {
        usize::from(!matches!(start, Start::Parallel))
    };
    if inline_jobs == jobs {
        return run_inline(0..jobs, cancel, &paint, &mut ready);
    }
    let concurrent = matches!(start, Start::FirstConcurrent);
    let background = (slots.count() - usize::from(concurrent)).min(jobs - inline_jobs);
    if !concurrent {
        run_inline(0..inline_jobs, cancel, &paint, &mut ready)?;
    }
    if super::is_cancelled(Some(cancel)) {
        return None;
    }
    let next = AtomicUsize::new(inline_jobs);
    let failed = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let worker = |tx: std::sync::mpsc::SyncSender<T>| {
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
    };
    let receive = |started: bool| {
        if concurrent {
            // Do not publish another tile before the anchor. Disconnect
            // producers before joining them if the first delivery fails.
            if run_inline(0..1, cancel, &paint, &mut ready).is_none() {
                failed.store(true, Ordering::Relaxed);
                drop(rx);
                return None;
            }
        }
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
    };
    #[cfg(all(feature = "vello-draft", target_os = "windows"))]
    if let Some(pool) = pool() {
        return pool.in_place_scope(|scope| {
            for _ in 0..background {
                let tx = tx.clone();
                scope.spawn(move |_| worker(tx));
            }
            drop(tx);
            receive(true)
        });
    }
    std::thread::scope(|scope| {
        let mut started = false;
        for _ in 0..background {
            let tx = tx.clone();
            started |= std::thread::Builder::new()
                .spawn_scoped(scope, move || worker(tx))
                .is_ok();
        }
        drop(tx);
        receive(started)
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
    fn batches_finish_all_destinations_and_report_failure() {
        let done = AtomicUsize::new(0);
        for fail in [true, false] {
            let jobs = (0..2)
                .map(|i| {
                    let count = &done;
                    move || {
                        count.fetch_add(1, Ordering::Relaxed);
                        (!fail || i == 0).then_some(())
                    }
                })
                .collect();
            assert_eq!(batch(jobs).is_none(), fail);
        }
        assert_eq!(done.load(Ordering::Relaxed), 4);
    }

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
    fn parallel_tiles_publish_anchor_first_and_release_waiting_senders() {
        let cancel = AtomicBool::new(false);
        let caller = std::thread::current().id();
        for stop in [false, true] {
            let mut seen = Vec::new();
            let result = run(12, 3, Start::FirstConcurrent, &cancel, |index| {
                if index == 0 {
                    assert_eq!(std::thread::current().id(), caller);
                }
                Some(index)
            }, |index| {
                seen.push(index);
                (!stop).then_some(())
            });
            assert_eq!(seen.first(), Some(&0));
            assert_eq!(result.is_none(), stop);
            seen.sort_unstable();
            assert_eq!(seen, (0..if stop { 1 } else { 12 }).collect::<Vec<_>>());
        }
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
