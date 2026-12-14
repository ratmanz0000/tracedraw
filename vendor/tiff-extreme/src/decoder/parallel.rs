use super::{
    CompressionMethod, Decoder, EndianReader, PlanarConfiguration, TiffError, TiffResult,
    ValueReader,
};
use std::io::{self, Cursor};

impl<T: AsRef<[u8]>> Decoder<Cursor<T>> {
    /// Decode a memory-backed frame into a caller-provided buffer.
    ///
    /// Independent compressed strips or tile rows write to disjoint output bands.
    /// The worker count includes the caller and is capped at eight. Each worker
    /// has its own decompressor and scratch space. Limits apply per segment.
    /// Zero or one worker, unsupported layouts and small frames use serial decoding.
    /// As with read_image_bytes, the stream position after decoding is unspecified.
    pub fn read_image_bytes_parallel(
        &mut self,
        buffer: &mut [u8],
        workers: usize,
    ) -> TiffResult<()> {
        if workers < 2
            || cfg!(target_family = "wasm")
            || self.image.planar_config != PlanarConfiguration::Chunky
            || !matches!(
                self.image.compression_method,
                CompressionMethod::Deflate
                    | CompressionMethod::OldDeflate
                    | CompressionMethod::LZW
                    | CompressionMethod::PackBits
            )
        {
            return self.read_image_bytes(buffer);
        }
        let planes = self.image.readout_for_image()?.to_plane_layout()?;
        planes.used_planes(buffer)?;
        let layout = &planes.readout;
        let stride = layout.chunk_col_stride;
        let size = layout.plane_stride;
        let across = layout.chunks_across as usize;
        if size < 256 * 1024 || stride == 0 || across == 0 || stride >= size {
            return self.read_image_bytes(buffer);
        }
        let bands = size.div_ceil(stride);
        if bands.checked_mul(across) != Some(layout.chunks_per_plane as usize) {
            return self.read_image_bytes(buffer);
        }
        let group = bands.div_ceil(workers.min(8));
        let span = group.checked_mul(stride).ok_or(TiffError::LimitsExceeded)?;
        let out = buffer.get_mut(..size).ok_or(TiffError::LimitsExceeded)?;

        let image = &self.image;
        let order = self.value_reader.reader.byte_order;
        let bigtiff = self.value_reader.bigtiff;
        let limits = &self.value_reader.limits;
        let bytes = self.value_reader.reader.inner().get_ref().as_ref();
        let decode = |index: usize, block: &mut [u8]| -> TiffResult<()> {
            let mut reader = ValueReader {
                reader: EndianReader::new(Cursor::new(bytes), order),
                bigtiff,
                limits: limits.clone(),
            };
            let mut scratch = super::stream::Scratch::default();
            for (row, band) in block.chunks_mut(stride).enumerate() {
                let first = (index * group + row) * across;
                for x in 0..across {
                    let chunk = first + x;
                    let offset = *image
                        .chunk_offsets
                        .get(chunk)
                        .ok_or(TiffError::LimitsExceeded)?;
                    let start = x
                        .checked_mul(layout.chunk_row_stride)
                        .ok_or(TiffError::LimitsExceeded)?;
                    let dest = band.get_mut(start..).ok_or(TiffError::LimitsExceeded)?;
                    reader.reader.goto_offset(offset)?;
                    image.expand_chunk_with_scratch(
                        &mut reader,
                        dest,
                        layout,
                        chunk as u32,
                        &mut scratch,
                    )?;
                }
            }
            Ok(())
        };
        std::thread::scope(|scope| {
            let (head, tail) = out.split_at_mut(span);
            let mut handles = Vec::new();
            for (i, block) in tail.chunks_mut(span).enumerate() {
                let job = &decode;
                handles.push(
                    std::thread::Builder::new().spawn_scoped(scope, move || job(i + 1, block))?,
                );
            }
            let mut result = decode(0, head);
            for handle in handles {
                let part = handle
                    .join()
                    .map_err(|_| io::Error::other("TIFF worker failed"))?;
                result = result.and(part);
            }
            result
        })
    }
}
