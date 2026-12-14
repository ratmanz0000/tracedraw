use super::{
    Decoder, PlanarConfiguration, TiffError, TiffResult, TiffUnsupportedError, UsageError,
};
use std::{
    collections::BTreeMap,
    io::{self, Read, Seek},
};

// Sparse words: only materialize groups of 64 intersecting the current view.
#[derive(Default)]
struct Mask(Vec<(u32, u64)>);
impl Mask {
    fn add_row(&mut self, mut start: u32, end: u32) {
        while start <= end {
            let word = start / 64;
            let last = end.min(start | 63);
            let bits = (u64::MAX << (start % 64)) & (u64::MAX >> (63 - last % 64));
            match self.0.last_mut() {
                Some((key, mask)) if *key == word => *mask |= bits,
                _ => self.0.push((word, bits)),
            }
            if last == end {
                break;
            }
            start = last + 1;
        }
    }
    fn difference<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = u32> + 'a {
        let mut cursor = 0;
        self.0.iter().flat_map(move |&(word, mask)| {
            while other.0.get(cursor).is_some_and(|&(key, _)| key < word) {
                cursor += 1;
            }
            let old = other
                .0
                .get(cursor)
                .filter(|&&(key, _)| key == word)
                .map_or(0, |&(_, bits)| bits);
            let mut bits = mask & !old;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let id = word * 64 + bits.trailing_zeros();
                bits &= bits - 1;
                Some(id)
            })
        })
    }
}

/// Holds the decoded strips or tiles intersecting the last window.
/// The decoder stays borrowed so cached data cannot cross frames.
pub struct WindowReader<'a, R: Read + Seek> {
    decoder: &'a mut Decoder<R>,
    chunks: BTreeMap<u32, Vec<u8>>,
    previous: Mask,
    current: Mask,
}

impl<R: Read + Seek> Decoder<R> {
    /// Start an empty window cache for this frame.
    pub fn window_reader(&mut self) -> WindowReader<'_, R> {
        WindowReader {
            decoder: self,
            chunks: BTreeMap::new(),
            previous: Mask::default(),
            current: Mask::default(),
        }
    }
}

impl<R: Read + Seek> WindowReader<'_, R> {
    /// Read a nonempty in-bounds pixel rectangle into tightly packed rows.
    /// Supports interleaved 8/16-bit samples in native byte order.
    /// Returns the number of newly decoded chunks. Strips span the full width.
    /// The visible chunks must fit the decoder's decoding buffer limit.
    pub fn read_window(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        out: &mut [u8],
    ) -> TiffResult<usize> {
        let image = &self.decoder.image;
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid TIFF window");
        let right = x.checked_add(width).ok_or_else(invalid)?;
        let bottom = y.checked_add(height).ok_or_else(invalid)?;
        if width == 0 || height == 0 || right > image.width || bottom > image.height {
            return Err(invalid().into());
        }
        if image.planar_config != PlanarConfiguration::Chunky {
            return Err(
                TiffUnsupportedError::UnsupportedPlanarConfig(Some(image.planar_config)).into(),
            );
        }
        let color = image.colortype()?;
        if !matches!(color.bit_depth(), 8 | 16) {
            return Err(TiffUnsupportedError::UnsupportedColorType(color).into());
        }
        let bpp = usize::from(color.num_samples()) * usize::from(color.bit_depth() / 8);
        let bytes = |w: u32, h: u32| {
            (w as usize)
                .checked_mul(h as usize)
                .and_then(|v| v.checked_mul(bpp))
                .ok_or(TiffError::LimitsExceeded)
        };
        let needed = bytes(width, height)?;
        if out.len() < needed {
            return Err(UsageError::InsufficientOutputBufferSize {
                needed,
                provided: out.len(),
            }
            .into());
        }
        let (cw, ch) = image.chunk_dimensions()?;
        let across = image.width.div_ceil(cw);
        let (left, top, last, end) = (x / cw, y / ch, (right - 1) / cw, (bottom - 1) / ch);
        let limit = self.decoder.value_reader.limits.decoding_buffer_size;
        let count = u64::from(last - left + 1) * u64::from(end - top + 1);
        // Bound metadata too, even for tiny chunks.
        if count > limit as u64 / 64 || count > image.chunk_offsets.len() as u64 {
            return Err(TiffError::LimitsExceeded);
        }
        let span_w = image.width.min(last.saturating_add(1).saturating_mul(cw)) - left * cw;
        let span_h = image.height.min(end.saturating_add(1).saturating_mul(ch)) - top * ch;
        if bytes(span_w, span_h)? > limit {
            return Err(TiffError::LimitsExceeded);
        }
        self.current.0.clear();
        for row in top..=end {
            let base = row.checked_mul(across).ok_or(TiffError::LimitsExceeded)?;
            let max = base.checked_add(last).ok_or(TiffError::LimitsExceeded)?;
            if max as usize >= image.chunk_offsets.len() {
                return Err(UsageError::InvalidChunkIndex(max).into());
            }
            self.current.add_row(base + left, max);
        }
        for id in self.previous.difference(&self.current) {
            self.chunks.remove(&id);
        }
        let mut decoded = 0;
        let update = self
            .current
            .difference(&self.previous)
            .try_for_each(|id| -> TiffResult<()> {
                let (w, h) = self.decoder.image.chunk_data_dimensions(id)?;
                let mut data = vec![0; bytes(w, h)?];
                self.decoder.read_chunk_bytes(id, &mut data)?;
                self.chunks.insert(id, data);
                decoded += 1;
                Ok(())
            });
        if let Err(err) = update {
            self.chunks.clear();
            self.previous.0.clear();
            return Err(err);
        }
        std::mem::swap(&mut self.previous, &mut self.current);
        let stride = bytes(width, 1)?;
        for (&id, data) in &self.chunks {
            let (cx, cy) = ((id % across) * cw, (id / across) * ch);
            let (w, h) = self.decoder.image.chunk_data_dimensions(id)?;
            let x0 = x.max(cx);
            let len = bytes(right.min(cx + w) - x0, 1)?;
            let input = bytes(w, 1)?;
            for row in y.max(cy)..bottom.min(cy + h) {
                let src = (row - cy) as usize * input + bytes(x0 - cx, 1)?;
                let dst = (row - y) as usize * stride + bytes(x0 - x, 1)?;
                let source = data.get(src..src + len).ok_or(TiffError::LimitsExceeded)?;
                out.get_mut(dst..dst + len)
                    .ok_or(TiffError::LimitsExceeded)?
                    .copy_from_slice(source);
            }
        }
        Ok(decoded)
    }
}
