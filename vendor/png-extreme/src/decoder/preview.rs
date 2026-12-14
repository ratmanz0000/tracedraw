use super::{Decoder, DecodingError, OutputInfo, ParameterErrorKind, Transformations};
use std::io::{BufRead, Seek};

// Inverse nearest-neighbor mapping. Use u64 products even on 32-bit targets.
fn sample(i: u32, src: u32, dst: u32) -> u32 {
    ((u64::from(i) * u64::from(src) + u64::from(src / 2)) / u64::from(dst)) as u32
}

impl<R: BufRead + Seek> Decoder<R> {
    /// Decode a static image into a smaller buffer using center sampling.
    /// Expands palettes, low bit depths and transparency. Honors STRIP_16.
    /// All source rows are inflated, but no full-size output is allocated.
    pub fn read_preview(
        mut self,
        width: u32,
        height: u32,
        out: &mut [u8],
    ) -> Result<OutputInfo, DecodingError> {
        let (w, h) = self.read_header_info()?.size();
        self.read_scaled_region((0, 0, w, h), (width, height), out)
    }

    /// Crop (left, top, width, height) in source pixels and optionally
    /// reduce it to the requested (width, height). Supports Adam7.
    /// Use next_frame for animation. No gamma conversion or smoothing.
    pub fn read_scaled_region(
        mut self,
        region: (u32, u32, u32, u32),
        size: (u32, u32),
        out: &mut [u8],
    ) -> Result<OutputInfo, DecodingError> {
        let (x, y, w, h) = region;
        let (width, height) = size;
        self.transform.insert(Transformations::EXPAND);
        let mut reader = self.read_info()?;
        let info = reader.info();
        if info.animation_control.is_some()
            || info.frame_control.is_some()
            || width == 0
            || height == 0
            || width > w
            || height > h
            || w > info.width
            || h > info.height
            || x > info.width - w
            || y > info.height - h
        {
            return Err(DecodingError::Parameter(
                ParameterErrorKind::InvalidPreview.into(),
            ));
        }
        let (color_type, bit_depth) = reader.output_color_type();
        let bpp = color_type.samples() * (bit_depth as usize / 8);
        let line_size = reader
            .output_line_size(width)
            .ok_or(DecodingError::LimitsExceeded)?;
        let needed = line_size
            .checked_mul(height as usize)
            .ok_or(DecodingError::LimitsExceeded)?;
        if out.len() < needed {
            return Err(DecodingError::Parameter(
                ParameterErrorKind::ImageBufferSize {
                    expected: needed,
                    actual: out.len(),
                }
                .into(),
            ));
        }
        while let Some(row) = reader.next_interlaced_row()? {
            let (sy, offset, step) = match row.interlace().get_adam7_info() {
                Some(pass) => pass.row_geometry(),
                None => (row.interlace().line_number(), 0, 1),
            };
            if sy < y || sy >= y + h {
                continue;
            }
            let dy = ((u64::from(sy - y) * u64::from(height)).saturating_sub(u64::from(h / 2)))
                .div_ceil(u64::from(h)) as u32;
            if dy >= height || sample(dy, h, height) != sy - y {
                continue;
            }
            let start = dy as usize * line_size;
            let dest = &mut out[start..start + line_size];
            if step == 1 && w == width {
                let left = x as usize * bpp;
                dest.copy_from_slice(&row.data()[left..left + line_size]);
            } else {
                for (dx, pixel) in dest.chunks_exact_mut(bpp).enumerate() {
                    let sx = x + sample(dx as u32, w, width);
                    if sx >= offset && (sx - offset) % step == 0 {
                        let pos = ((sx - offset) / step) as usize * bpp;
                        pixel.copy_from_slice(&row.data()[pos..pos + bpp]);
                    }
                }
            }
        }
        reader.finish()?;
        Ok(OutputInfo {
            width,
            height,
            color_type,
            bit_depth,
            line_size,
        })
    }
}
