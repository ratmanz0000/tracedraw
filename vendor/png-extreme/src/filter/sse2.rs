//! SSE2 is part of the x86-64 baseline. Other targets keep the portable filters.
use super::{BytesPerPixel, RowFilter};
use safe_arch::*;

#[inline]
pub(super) fn try_row(filter: RowFilter, bpp: BytesPerPixel, prev: &[u8], row: &mut [u8]) -> bool {
    match (filter, bpp) {
        (RowFilter::Sub, BytesPerPixel::One) => sub::<1, 16>(row),
        (RowFilter::Sub, BytesPerPixel::Two) => sub::<2, 16>(row),
        (RowFilter::Sub, BytesPerPixel::Four) => sub::<4, 16>(row),
        (RowFilter::Sub, BytesPerPixel::Three) => sub::<3, 12>(row),
        (RowFilter::Avg, BytesPerPixel::Six) if !prev.is_empty() => predict::<6, false>(prev, row),
        (RowFilter::Avg, BytesPerPixel::Four) if !prev.is_empty() => predict::<4, false>(prev, row),
        (RowFilter::Avg, BytesPerPixel::Eight) if !prev.is_empty() => {
            predict::<8, false>(prev, row)
        }
        (RowFilter::Paeth, BytesPerPixel::Four) if !prev.is_empty() => {
            predict::<4, true>(prev, row)
        }
        (RowFilter::Paeth, BytesPerPixel::Eight) if !prev.is_empty() => {
            predict::<8, true>(prev, row)
        }
        _ => return false,
    }
    true
}

// Inclusive prefix sums stay within a byte channel. RGB blocks hold
// four whole pixels so the next block starts on the same channel.
fn sub<const B: usize, const N: usize>(row: &mut [u8]) {
    let mut carry = m128i::default();
    let mut chunks = row.chunks_exact_mut(N);
    for part in &mut chunks {
        let mut x = load::<N>(part);
        if B == 3 {
            x = add_i8_m128i(x, byte_shl_imm_u128_m128i::<3>(x));
            x = add_i8_m128i(x, byte_shl_imm_u128_m128i::<6>(x));
        } else {
            if B == 1 {
                x = add_i8_m128i(x, byte_shl_imm_u128_m128i::<1>(x));
            }
            if B <= 2 {
                x = add_i8_m128i(x, byte_shl_imm_u128_m128i::<2>(x));
            }
            x = add_i8_m128i(x, byte_shl_imm_u128_m128i::<4>(x));
            x = add_i8_m128i(x, byte_shl_imm_u128_m128i::<8>(x));
        }
        let arr = <[u8; 16]>::from(add_i8_m128i(x, carry));
        part.copy_from_slice(&arr[..N]);
        // Compute the next carry from this block's independent local sum.
        // This leaves only one vector addition on the cross-block path.
        let local = <[u8; 16]>::from(x);
        let last = m128i::from(core::array::from_fn::<u8, 16, _>(|i| local[N - B + i % B]));
        carry = add_i8_m128i(carry, last);
    }
    let mut left = <[u8; 16]>::from(carry);
    for (i, v) in chunks.into_remainder().iter_mut().enumerate() {
        *v = v.wrapping_add(left[i % B]);
        left[i % B] = *v;
    }
}

#[inline(always)]
fn load<const B: usize>(bytes: &[u8]) -> m128i {
    let mut tmp = [0u8; 16];
    tmp[..B].copy_from_slice(bytes);
    m128i::from(tmp)
}

fn predict<const B: usize, const PAETH: bool>(prev: &[u8], row: &mut [u8]) {
    let zero = m128i::default();
    let ones = set_splat_i8_m128i(-1);
    let mut left = if PAETH { zero } else { ones };
    let mut corner = zero;
    for (p, c) in prev.chunks_exact(B).zip(row.chunks_exact_mut(B)) {
        let top = load::<B>(p);
        let raw = load::<B>(c);
        let value = if PAETH {
            let b = unpack_low_i8_m128i(top, zero);
            let a = left;
            // Apply the scalar threshold predictor in signed 16-bit lanes.
            let limit = sub_i16_m128i(
                add_i16_m128i(corner, add_i16_m128i(corner, corner)),
                add_i16_m128i(a, b),
            );
            let lo = min_i16_m128i(a, b);
            let hi = max_i16_m128i(a, b);
            let first = cmp_gt_mask_i16_m128i(hi, limit);
            let second = cmp_gt_mask_i16_m128i(limit, lo);
            let t = (first & corner) | (!first & lo);
            let pred = (second & t) | (!second & hi);
            corner = b;
            left = add_i16_m128i(unpack_low_i8_m128i(raw, zero), pred) & set_splat_i16_m128i(255);
            pack_i16_to_u8_m128i(left, zero)
        } else {
            // Complemented bytes turn SSE2 rounded-up average into PNG floor average.
            left = sub_i8_m128i(average_u8_m128i(left, !top), raw);
            !left
        };
        c.copy_from_slice(&<[u8; 16]>::from(value)[..B]);
    }
}

#[test]
fn vector_rows_match_scalar_predictors() {
    for b in [1usize, 2, 3, 4, 6, 8] {
        let bpp = BytesPerPixel::from_usize(b);
        for width in (1..=172).chain([257, 2049]) {
            let n = b * width;
            let above: Vec<u8> = (0..n).map(|i| (i * 119 + i / 11 + width) as u8).collect();
            for first in [false, true] {
                let prev = if first { &[][..] } else { &above[..] };
                for mode in [RowFilter::Sub, RowFilter::Avg, RowFilter::Paeth] {
                    let mut guarded: Vec<u8> = (0..n + 2)
                        .map(|i| (i * 71 + i / 7 + width * 43) as u8)
                        .collect();
                    let mut expected = guarded.clone();
                    for i in 0..n {
                        let left = if i >= b { expected[i + 1 - b] } else { 0 };
                        let top = if first { 0 } else { above[i] };
                        let corner = if first || i < b { 0 } else { above[i - b] };
                        let pred = match mode {
                            RowFilter::Sub => left,
                            RowFilter::Avg => ((left as u16 + top as u16) / 2) as u8,
                            _ => super::paeth::filter_paeth(left, top, corner),
                        };
                        expected[i + 1] = expected[i + 1].wrapping_add(pred);
                    }
                    super::unfilter(mode, bpp, prev, &mut guarded[1..n + 1]);
                    assert_eq!(guarded, expected, "{mode:?} {width} {b} {first}");
                }
            }
        }
    }
}
