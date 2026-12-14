use super::{Decoder, DecodingError, Limits, OutputInfo, Transformations};
use std::io::Cursor;

/// One independent first-frame request. The caller owns both buffers.
pub struct DecodeJob<'a> {
    /// Complete encoded PNG.
    pub input: &'a [u8],
    /// Pixel storage for the requested transformations.
    pub output: &'a mut [u8],
    /// Same semantics as Decoder::set_transformations.
    pub transformations: Transformations,
    /// Per-decoder memory limit.
    pub limits: Limits,
}

impl<'a> DecodeJob<'a> {
    /// Use identity transformations and default limits.
    pub fn new(input: &'a [u8], output: &'a mut [u8]) -> Self {
        Self {
            input,
            output,
            transformations: Transformations::IDENTITY,
            limits: Limits::default(),
        }
    }
    fn decode(&mut self) -> Result<OutputInfo, DecodingError> {
        let mut decoder = Decoder::new(Cursor::new(self.input));
        decoder.set_limits(self.limits);
        decoder.set_transformations(self.transformations);
        let mut reader = decoder.read_info()?;
        let info = reader.next_frame_serial(self.output)?;
        reader.finish()?;
        Ok(info)
    }
}

/// Decode the first frame of each PNG, returning results in input order.
/// Zero chooses the available concurrency, one forces serial execution.
/// Each failed input yields its own error. Batch workers never start nested
/// frame pipelines. WebAssembly processes jobs serially. The automatic
/// mode also runs batches under 64 KiB of encoded data serially.
pub fn decode_batch(
    jobs: &mut [DecodeJob<'_>],
    max_threads: usize,
) -> Vec<Result<OutputInfo, DecodingError>> {
    #[cfg(target_family = "wasm")]
    let _ = max_threads;
    #[cfg(not(target_family = "wasm"))]
    if jobs.len() > 1
        && max_threads != 1
        && (max_threads != 0
            || jobs
                .iter()
                .map(|job| job.input.len())
                .fold(0usize, usize::saturating_add)
                >= 64 * 1024)
    {
        let limit = if max_threads == 0 {
            usize::MAX
        } else {
            max_threads
        };
        let count = jobs.len().min(limit).min(native::capacity());
        if count > 1 {
            let mut results: Vec<_> = (0..jobs.len())
                .map(|_| Err(DecodingError::LimitsExceeded))
                .collect();
            let queue = std::sync::Mutex::new(jobs.iter_mut().zip(results.iter_mut()));
            let work = || loop {
                let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                let Some((job, slot)) = next else { break };
                *slot = job.decode();
            };
            std::thread::scope(|scope| {
                for _ in 1..count {
                    let Some(permit) = native::reserve() else {
                        break;
                    };
                    if std::thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            let _permit = permit;
                            work();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                work();
            });
            return results;
        }
    }
    jobs.iter_mut().map(DecodeJob::decode).collect()
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use super::super::Reader;
    use super::DecodingError;
    use crate::filter::{unfilter, RowFilter};
    use std::io::{self, BufRead, Seek};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::sync_channel,
        OnceLock,
    };

    static IN_USE: AtomicUsize = AtomicUsize::new(0);
    pub(super) fn capacity() -> usize {
        static LIMIT: OnceLock<usize> = OnceLock::new();
        *LIMIT.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(8)))
    }
    pub(super) struct Permit;
    impl Drop for Permit {
        fn drop(&mut self) {
            IN_USE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    pub(super) fn reserve() -> Option<Permit> {
        let max = capacity() - 1;
        IN_USE
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                (v < max).then_some(v + 1)
            })
            .ok()
            .map(|_| Permit)
    }

    impl<R: BufRead + Seek> Reader<R> {
        pub(in crate::decoder) fn first_rows_and_pipeline(
            &mut self,
            buf: &mut [u8],
            stride: usize,
        ) -> Result<(), DecodingError> {
            let rowlen = self.subframe.rowlen;
            let (sample, rest) = buf.split_at_mut(8 * stride);
            let mut expensive = 0;
            for row in sample.chunks_exact_mut(stride) {
                let in_place = self.prepare_row(rowlen)?;
                if matches!(
                    self.unfiltering_buffer.curr_row_filter()?,
                    RowFilter::Paeth | RowFilter::Avg
                ) {
                    expensive += 1;
                }
                self.unfilter_prepared(rowlen, in_place)?;
                row.copy_from_slice(self.unfiltering_buffer.prev_row());
                self.subframe.current_interlace_info = self.subframe.interlace_info_iter.next();
            }
            if expensive >= 3 {
                if let Some(permit) = reserve() {
                    let prev = &sample[sample.len() - stride..];
                    let bpp = self.bpp;
                    let ran = std::thread::scope(|scope| -> Result<bool, DecodingError> {
                        const N: usize = 64;
                        type Stripe<'a> = ([RowFilter; N], &'a mut [u8]);
                        let (send, recv) = sync_channel::<Stripe<'_>>(2);
                        let Ok(worker) =
                            std::thread::Builder::new().spawn_scoped(scope, move || {
                                let _permit = permit;
                                let mut above = prev;
                                for (filters, rows) in recv {
                                    for (row, filter) in rows.chunks_exact_mut(stride).zip(filters)
                                    {
                                        unfilter(filter, bpp, above, row);
                                        above = row;
                                    }
                                }
                            })
                        else {
                            return Ok(false);
                        };
                        let lines = (128 * 1024 / stride).clamp(1, N);
                        for rows in rest.chunks_mut(lines * stride) {
                            let mut filters = [RowFilter::NoFilter; N];
                            for (row, filter) in rows.chunks_exact_mut(stride).zip(&mut filters) {
                                self.prepare_row(rowlen)?;
                                *filter = self.unfiltering_buffer.take_filtered(row)?;
                                self.subframe.current_interlace_info =
                                    self.subframe.interlace_info_iter.next();
                            }
                            send.send((filters, rows))
                                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                        }
                        drop(send);
                        worker
                            .join()
                            .map_err(|_| io::Error::from(io::ErrorKind::Other))?;
                        Ok(true)
                    })?;
                    if ran {
                        return Ok(());
                    }
                }
            }
            for row in rest.chunks_exact_mut(stride) {
                self.next_interlaced_row_impl(rowlen, row)?;
            }
            Ok(())
        }
    }
}
