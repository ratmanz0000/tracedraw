//! Consume the original antialiased coverage in eight-pixel blocks.
//! A uniform word needs no per-pixel blending. Mixed words and short
//! row tails keep the exact integer rounding of the scalar operations.

type Pixel = [u8; 4];

#[inline]
fn blend(dst: &mut Pixel, src: &Pixel, cover: u8) {
    match cover {
        0 => {}
        255 => *dst = *src,
        _ => {
            let k = u16::from(cover);
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = ((u16::from(*d) * (255 - k) + u16::from(s) * k + 127) / 255) as u8;
            }
        }
    }
}

/// An unfilled clip interpolates between the backdrop and the painted layer.
pub(super) fn composite(dst: &mut [Pixel], src: &[Pixel], mask: &[u8]) {
    let (blocks, tail) = dst.as_chunks_mut::<8>();
    let (colors, rest) = src.as_chunks::<8>();
    let (words, end) = mask.as_chunks::<8>();
    for ((d, s), &word) in blocks.iter_mut().zip(colors).zip(words) {
        match u64::from_ne_bytes(word) {
            0 => {}
            u64::MAX => *d = *s,
            _ => {
                for ((d, s), k) in d.iter_mut().zip(s).zip(word) {
                    blend(d, s, k);
                }
            }
        }
    }
    for ((d, s), &k) in tail.iter_mut().zip(rest).zip(end) {
        blend(d, s, k);
    }
}

#[inline]
fn limit([r, g, b, a]: &mut Pixel, cover: u8) {
    *a = ((u16::from(*a) * u16::from(cover) + 127) / 255) as u8;
    *r = (*r).min(*a);
    *g = (*g).min(*a);
    *b = (*b).min(*a);
}

/// Pattern layers have the mask's exact dimensions. Clamp premultiplied
/// channels to the new alpha only at partially covered edges.
pub(super) fn clip(layer: &mut [Pixel], mask: &[u8]) {
    let (blocks, tail) = layer.as_chunks_mut::<8>();
    let (words, end) = mask.as_chunks::<8>();
    for (pixels, &word) in blocks.iter_mut().zip(words) {
        match u64::from_ne_bytes(word) {
            0 => *pixels = [[0; 4]; 8],
            u64::MAX => {}
            _ => {
                for (p, k) in pixels.iter_mut().zip(word) {
                    limit(p, k);
                }
            }
        }
    }
    for (p, &k) in tail.iter_mut().zip(end) {
        limit(p, k);
    }
}

/// The largest absolute noise numerator is 256 * coverage. Below 128
/// coverage the integer division by 128 * 255 always rounds toward zero.
/// The high bits therefore identify every lane that could change.
pub(super) fn dither(dst: &mut [Pixel], mask: &[u8], x: i32, y: i32) {
    const HIGH_BITS: u64 = 0x8080_8080_8080_8080;
    let seed = (y as u32).wrapping_mul(0xD816_3841);
    let mut x = x as u32;
    let (blocks, tail) = dst.as_chunks_mut::<8>();
    let (words, end) = mask.as_chunks::<8>();
    for (pixels, &word) in blocks.iter_mut().zip(words) {
        let active = u64::from_le_bytes(word) & HIGH_BITS;
        if word == [255; 8] {
            for (i, pixel) in pixels.iter_mut().enumerate() {
                noise(pixel, 255, x.wrapping_add(i as u32), seed);
            }
        } else if active != 0 {
            for (i, (pixel, cover)) in pixels.iter_mut().zip(word).enumerate() {
                if cover >= 128 {
                    noise(pixel, cover, x.wrapping_add(i as u32), seed);
                }
            }
        }
        x = x.wrapping_add(8);
    }
    for (i, (pixel, &cover)) in tail.iter_mut().zip(end).enumerate() {
        if cover >= 128 {
            noise(pixel, cover, x.wrapping_add(i as u32), seed);
        }
    }
}

#[inline]
fn noise([r, g, b, alpha]: &mut Pixel, cover: u8, x: u32, seed: u32) {
    let mut z = x.wrapping_mul(0x8DA6_B343) ^ seed;
    z ^= z >> 13;
    z = z.wrapping_mul(0x9E37_79B1);
    z ^= z >> 16;
    let value = (z & 0xFF) as i32 - 128;
    let n = if cover == 255 {
        value / 64
    } else {
        value * 2 * i32::from(cover) / (128 * 255)
    };
    for channel in [r, g, b] {
        *channel = (i32::from(*channel) + n).clamp(0, i32::from(*alpha)) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(dst: &mut [Pixel], src: &[Pixel], mask: &[u8]) {
        for ((d, s), &k) in dst.iter_mut().zip(src).zip(mask) {
            match k {
                0 => {}
                255 => *d = *s,
                _ => {
                    let k = u16::from(k);
                    for (d, &s) in d.iter_mut().zip(s) {
                        *d = ((u16::from(*d) * (255 - k) + u16::from(s) * k + 127) / 255) as u8;
                    }
                }
            }
        }
    }

    #[test]
    fn all_coverages_and_tails_match_scalar_pixels() {
        for tail in 0..8 {
            let mut mask = vec![0; 8];
            mask.extend([255; 8]);
            mask.extend(0..=255);
            mask.extend(1..=tail);
            let src = vec![[19, 63, 167, 183]; mask.len()];
            let mut dst = vec![[71, 207, 33, 220]; mask.len()];
            let mut expected = dst.clone();
            reference(&mut expected, &src, &mask);
            composite(&mut dst, &src, &mask);
            assert_eq!(dst, expected);

            for alpha in 0..=255u8 {
                let mut pixels = vec![[alpha, alpha / 2, alpha / 3, alpha]; mask.len()];
                let mut expected = pixels.clone();
                for (pixel, &k) in expected.iter_mut().zip(&mask) {
                    let a = ((u32::from(alpha) * u32::from(k) + 127) / 255) as u8;
                    for channel in pixel {
                        *channel = (*channel).min(a);
                    }
                }
                clip(&mut pixels, &mask);
                assert_eq!(pixels, expected);
            }
        }
    }

    #[test]
    fn dither_preserves_the_scalar_hash_at_fractional_edges() {
        for tail in 0..8 {
            let mask: Vec<_> = (0..65536 + tail)
                .map(|i| (i / 256).min(255) as u8)
                .collect();
            let mut pixels = vec![[0, 57, 212, 212]; mask.len()];
            let mut expected = pixels.clone();
            for (i, (p, &k)) in expected.iter_mut().zip(&mask).enumerate() {
                let mut z = ((i as i32 - 71) as u32).wrapping_mul(0x8DA6_B343)
                    ^ 93u32.wrapping_mul(0xD816_3841);
                z ^= z >> 13;
                z = z.wrapping_mul(0x9E37_79B1);
                z ^= z >> 16;
                let n = ((z & 255) as i32 - 128) * 2 * i32::from(k) / (128 * 255);
                for c in &mut p[..3] {
                    *c = (i32::from(*c) + n).clamp(0, 212) as u8;
                }
            }
            dither(&mut pixels, &mask, -71, 93);
            assert_eq!(pixels, expected);
        }
    }

    #[test]
    #[ignore = "release timing comparison for antialiased clipping"]
    fn curved_clip_times() {
        use std::{hint::black_box, time::Instant};
        use tiny_skia::{FillRule, Mask, PathBuilder, Transform};
        let (w, h) = (3840, 2160);
        for width in [4.5, 1900.25] {
            let mut path = PathBuilder::new();
            path.move_to(0.0, 0.0);
            path.cubic_to(3600.0, 400.5, 20.5, 1450.0, 3840.0, 2160.0);
            path.line_to(3840.0, 2160.0 - width);
            path.cubic_to(20.5, 1450.0 - width, 3600.0, 400.5 - width, 0.0, -width);
            path.close();
            let mut mask = Mask::new(w, h).unwrap();
            mask.fill_path(
                &path.finish().unwrap(),
                FillRule::EvenOdd,
                true,
                Transform::identity(),
            );
            let src = vec![[30, 45, 90, 117]; mask.data().len()];
            let mut expected = vec![[60, 123, 150, 172]; src.len()];
            let mut actual = expected.clone();
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..9 {
                for i in [round % 2, 1 - round % 2] {
                    let start = Instant::now();
                    if i == 0 {
                        reference(black_box(&mut expected), &src, mask.data());
                    } else {
                        composite(black_box(&mut actual), &src, mask.data());
                    }
                    times[i].push(start.elapsed());
                }
                assert!(actual == expected);
            }
            for t in &mut times {
                t.sort_unstable();
            }
            eprintln!(
                "4K curve width {width}: {:?} -> {:?}",
                times[0][4], times[1][4]
            );
        }
    }
}
