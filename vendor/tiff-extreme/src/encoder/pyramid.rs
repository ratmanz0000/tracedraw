use super::{colortype, TiffEncoder, TiffKind};
use crate::{tags::Tag, TiffError, TiffResult};
use std::io::{self, Seek, Write};

fn half<T: Copy + Into<u32> + TryFrom<u32>, const C: usize>(
    pixels: &[T],
    width: usize,
) -> TiffResult<Vec<T>> {
    let stride = width * C;
    let mut next = Vec::with_capacity(width.div_ceil(2) * (pixels.len() / stride).div_ceil(2) * C);
    let mut rows = pixels.chunks_exact(stride);
    while let Some(a) = rows.next() {
        let b = rows.next().unwrap_or(a);
        for x in (0..width).step_by(2) {
            for c in 0..C {
                let i = x * C + c;
                let j = (x + 1).min(width - 1) * C + c;
                let sum: u32 = a[i].into() + a[j].into() + b[i].into() + b[j].into();
                next.push(T::try_from((sum + 2) / 4).map_err(|_| TiffError::LimitsExceeded)?);
            }
        }
    }
    Ok(next)
}

macro_rules! pyramid {
    ($method:ident,$kind:ident,$sample:ty,$channels:expr) => {
        /// Write the base page and successive half-size images marked
        /// with NewSubfileType=1 in the main chain. Average each 2x2 group
        /// in sample space, rounding half up at every level.
        pub fn $method(
            &mut self,
            mut width: u32,
            mut height: u32,
            pixels: &[$sample],
            reductions: u8,
        ) -> TiffResult<()> {
            if width == 0
                || height == 0
                || (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|n| n.checked_mul($channels))
                    != Some(pixels.len())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid pyramid dimensions",
                )
                .into());
            }
            self.write_image::<colortype::$kind>(width, height, pixels)?;
            let mut level = std::borrow::Cow::Borrowed(pixels);
            for _ in 0..reductions {
                if width == 1 && height == 1 {
                    break;
                }
                level =
                    std::borrow::Cow::Owned(half::<$sample, $channels>(&level, width as usize)?);
                width = width.div_ceil(2);
                height = height.div_ceil(2);
                let mut image = self.new_image::<colortype::$kind>(width, height)?;
                image.encoder().write_tag(Tag::NewSubfileType, 1u32)?;
                image.write_data(&level)?;
            }
            Ok(())
        }
    };
}
impl<W: Write + Seek, K: TiffKind> TiffEncoder<W, K> {
    pyramid!(write_gray8_pyramid, Gray8, u8, 1);
    pyramid!(write_gray16_pyramid, Gray16, u16, 1);
    pyramid!(write_rgb8_pyramid, RGB8, u8, 3);
    pyramid!(write_rgb16_pyramid, RGB16, u16, 3);
}
