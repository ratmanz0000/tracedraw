use tiny_skia::Pixmap;

/// A sparse object layer placed on the destination at an integer offset.
/// Dense layers still benefit from tiny-skia's vectorized pipeline.
pub(super) fn try_draw(dst: &mut Pixmap, src: &Pixmap, x: u32, y: u32, opacity: f32) -> bool {
    let (w, h) = (src.width(), src.height());
    // Beyond this range the general sampler can lose its half-pixel centers.
    if x.saturating_add(w) > dst.width().min(1 << 23)
        || y.saturating_add(h) > dst.height().min(1 << 23)
        || u64::from(w) * u64::from(h) < 1024
        || !opacity.is_finite()
    {
        return false;
    }

    let w = w as usize;
    let h = h as usize;
    let (pixels, _) = src.data().as_chunks::<4>();
    // Use the scalar path only when at least three quarters of the samples
    // are empty. Sample both axes to include the interior.
    let mut painted = 0;
    for row in 0..8 {
        let start = ((2 * row + 1) * h / 16) * w;
        for col in 0..8 {
            painted += usize::from(pixels[start + (2 * col + 1) * w / 16][3] != 0);
        }
        if painted > 16 {
            return false;
        }
    }

    // A sparse object can have a dense horizontal stroke. For those bands
    // use the same SIMD sampler as the full-layer path, without a copy.
    let paint = tiny_skia::PixmapPaint {
        opacity,
        ..Default::default()
    };
    let stride = dst.width() as usize * 4;
    for (i, band) in src.data().chunks(32 * w * 4).enumerate() {
        let top = y as usize + i * 32;
        let rows = band.len() / (4 * w);
        if band.len() >= 16 * 1024 {
            let samples = (0..32).filter(|&j| band[((2 * j + 1) * rows * w / 64) * 4 + 3] != 0);
            if samples.take(12).count() == 12 {
                if let Some(image) = tiny_skia::PixmapRef::from_bytes(band, w as u32, rows as u32) {
                    dst.draw_pixmap(
                        x as i32,
                        top as i32,
                        image,
                        &paint,
                        tiny_skia::Transform::identity(),
                        None,
                    );
                    continue;
                }
            }
        }
        let left = x as usize * 4;
        for (src, dst) in band
            .chunks_exact(w * 4)
            .zip(dst.data_mut()[top * stride..].chunks_exact_mut(stride))
        {
            let dst = &mut dst[left..left + w * 4];
            let (blocks, tail) = src.as_chunks::<16>();
            let (out, remaining) = dst.as_chunks_mut::<16>();
            for (block, target) in blocks.iter().zip(out) {
                // Four alpha lanes in one unaligned, portable packed load.
                const ALPHAS: u128 = 0xff00_0000_u128 * 0x00000001_00000001_00000001_00000001;
                if u128::from_le_bytes(*block) & ALPHAS != 0 {
                    blend(block, target, opacity);
                }
            }
            blend(tail, remaining, opacity);
        }
    }
    true
}

#[inline]
fn blend(src: &[u8], dst: &mut [u8], opacity: f32) {
    const BYTE_TO_FLOAT: f32 = 1.0 / 255.0;
    for (src, dst) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        if src[3] == 0 {
            continue;
        }
        // Match tiny-skia's floating-point Nearest + SourceOver path,
        // including its operation order and x86 nearest-even rounding.
        let inv = 1.0 - (f32::from(src[3]) * BYTE_TO_FLOAT) * opacity;
        for (dst, src) in dst.iter_mut().zip(src) {
            let source = (f32::from(*src) * BYTE_TO_FLOAT) * opacity;
            let backdrop = (f32::from(*dst) * BYTE_TO_FLOAT) * inv;
            *dst = ((backdrop + source).clamp(0.0, 1.0) * 255.0).round_ties_even() as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::{PixmapPaint, Transform};

    #[test]
    fn sparse_object_layer_matches_tiny_skia() {
        let mut seed = 123_u32;
        let mut color = || {
            let mut random = || {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            };
            let a = random();
            [random().min(a), random().min(a), random().min(a), a]
        };
        for width in [31, 32, 33, 63, 64, 65] {
            let mut src = Pixmap::new(width, 39).unwrap();
            let mut back = Pixmap::new(width + 7, 46).unwrap();
            for (i, rgba) in src.data_mut().chunks_exact_mut(4).enumerate() {
                if i % 11 == 0 {
                    rgba.copy_from_slice(&color());
                }
            }
            for rgba in back.data_mut().chunks_exact_mut(4) {
                rgba.copy_from_slice(&color());
            }
            for opacity in [0.001, 0.1, 0.31, 0.5, 0.73, 0.999] {
                let mut expected = back.clone();
                let mut actual = back.clone();
                let paint = PixmapPaint {
                    opacity,
                    ..Default::default()
                };
                expected.draw_pixmap(3, 5, src.as_ref(), &paint, Transform::identity(), None);
                assert!(try_draw(&mut actual, &src, 3, 5, opacity));
                assert_eq!(
                    expected.data(),
                    actual.data(),
                    "width={width}, opacity={opacity}"
                );
            }
        }
    }

    #[test]
    fn dense_band_and_sparse_tail_match_the_full_sampler() {
        let mut src = Pixmap::new(193, 257).unwrap();
        for (i, rgba) in src.data_mut().chunks_exact_mut(4).enumerate() {
            if (32..64).contains(&(i / 193)) || i % 101 == 0 {
                rgba.copy_from_slice(&[17, 87, 138, 199]);
            }
        }
        let mut dst = Pixmap::new(201, 265).unwrap();
        dst.fill(tiny_skia::Color::WHITE);
        let mut reference = dst.clone();
        let paint = PixmapPaint {
            opacity: 0.31,
            ..Default::default()
        };
        reference.draw_pixmap(3, 5, src.as_ref(), &paint, Transform::identity(), None);
        assert!(try_draw(&mut dst, &src, 3, 5, paint.opacity));
        assert!(dst.data() == reference.data());
    }

    #[test]
    fn dense_and_out_of_bounds_layers_use_the_general_path() {
        let mut dst = Pixmap::new(64, 64).unwrap();
        let mut src = Pixmap::new(48, 48).unwrap();
        src.fill(tiny_skia::Color::BLACK);
        assert!(!try_draw(&mut dst, &src, 0, 0, 0.5));
        assert!(!try_draw(&mut dst, &src, 17, 0, 0.5));
        assert!(dst.data().iter().all(|byte| *byte == 0));
    }
}
