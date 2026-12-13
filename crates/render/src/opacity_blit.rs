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

    const BYTE_TO_FLOAT: f32 = 1.0 / 255.0;
    let stride = dst.width() as usize * 4;
    let x = x as usize * 4;
    for (src, dst) in src
        .data()
        .chunks_exact(w * 4)
        .zip(dst.data_mut().chunks_exact_mut(stride).skip(y as usize))
    {
        for (src, dst) in src
            .chunks_exact(4)
            .zip(dst[x..x + w * 4].chunks_exact_mut(4))
        {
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
    true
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
    fn dense_and_out_of_bounds_layers_use_the_general_path() {
        let mut dst = Pixmap::new(64, 64).unwrap();
        let mut src = Pixmap::new(48, 48).unwrap();
        src.fill(tiny_skia::Color::BLACK);
        assert!(!try_draw(&mut dst, &src, 0, 0, 0.5));
        assert!(!try_draw(&mut dst, &src, 17, 0, 0.5));
        assert!(dst.data().iter().all(|byte| *byte == 0));
    }
}
