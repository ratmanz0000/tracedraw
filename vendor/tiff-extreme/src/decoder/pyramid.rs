use super::{Decoder, EndianReader, Image, Tag, TiffResult, ValueReader};
use crate::{tags::IfdPointer, TiffFormatError};
use std::io::{self, Read, Seek};

impl<R: Read + Seek> Decoder<R> {
    /// Borrow the smallest compatible level covering the whole scaled page.
    /// Coordinates in the returned decoder are level pixels. Dropping it
    /// leaves the original page selected. Unmarked pages end the search.
    /// Inspect up to 64 consecutive reductions and 64 direct SubIFDs.
    pub fn pyramid_level(&mut self, width: u32, height: u32) -> TiffResult<Decoder<&mut R>> {
        if width == 0 || height == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty pyramid target").into());
        }
        let base = self
            .current_ifd
            .ok_or(TiffFormatError::ImageFileDirectoryNotFound)?;
        let (w, h) = self.dimensions()?;
        let mut best = base;
        let mut area = u64::from(w) * u64::from(h);
        if width <= w && height <= h && (width, height) != (w, h) {
            let orientation = self
                .find_tag_unsigned::<u16>(Tag::Orientation)?
                .unwrap_or(1);
            let subs = self
                .find_tag(Tag::SubIfd)?
                .map(|v| v.into_ifd_vec())
                .transpose()?
                .unwrap_or_default();
            let mut next = self.next_ifd;
            let mut seen = std::collections::HashSet::from([base]);
            // Follow only the marked prefix of the main chain. The SubIFD
            // array is independent and can also contain unrelated metadata.
            let mut children = subs.into_iter().take(64);
            for index in 0..128 {
                let direct = index >= 64 || next.is_none();
                let Some(ptr) = (if direct { children.next() } else { next.take() }) else {
                    break;
                };
                if ptr.0 == 0 || !seen.insert(ptr) {
                    continue;
                }
                let Ok(dir) = self.read_directory(ptr) else {
                    continue;
                };
                let mut tags = self.read_directory_tags(&dir);
                if !matches!(
                    tags.find_tag_unsigned::<u32>(Tag::NewSubfileType),
                    Ok(Some(1))
                ) {
                    continue;
                }
                if !direct {
                    next = dir.next();
                }
                let (Ok(Some(x)), Ok(Some(y))) = (
                    tags.find_tag_unsigned::<u32>(Tag::ImageWidth),
                    tags.find_tag_unsigned::<u32>(Tag::ImageLength),
                ) else {
                    continue;
                };
                let size = u64::from(x) * u64::from(y);
                // Permit one pixel of rounding when reducing odd sizes.
                let skew = (u64::from(x) * u64::from(h)).abs_diff(u64::from(y) * u64::from(w));
                if x < width
                    || y < height
                    || x > w
                    || y > h
                    || size >= area
                    || skew > u64::from(w.max(h))
                    || tags
                        .find_tag_unsigned::<u16>(Tag::Orientation)
                        .map(|v| v.unwrap_or(1))
                        .ok()
                        != Some(orientation)
                {
                    continue;
                }
                let Ok(candidate) = Image::from_reader(&mut self.value_reader, dir) else {
                    continue;
                };
                if candidate.colortype().ok() != Some(self.image.colortype()?)
                    || candidate.sample_format != self.image.sample_format
                    || candidate.photometric_interpretation != self.image.photometric_interpretation
                    || candidate.extra_samples != self.image.extra_samples
                    || candidate.planar_config != self.image.planar_config
                {
                    continue;
                }
                best = ptr;
                area = size;
            }
        }
        self.borrow_level(best)
    }

    fn borrow_level(&mut self, ptr: IfdPointer) -> TiffResult<Decoder<&mut R>> {
        let dir = self.read_directory(ptr)?;
        let image = Image::from_reader(&mut self.value_reader, dir)?;
        let order = self.byte_order();
        Ok(Decoder {
            current_ifd: Some(ptr),
            next_ifd: None,
            ifd_offsets: vec![ptr],
            seen_ifds: Default::default(),
            image,
            value_reader: ValueReader {
                reader: EndianReader::new(self.value_reader.reader.inner(), order),
                bigtiff: self.value_reader.bigtiff,
                limits: self.value_reader.limits.clone(),
            },
        })
    }
}
