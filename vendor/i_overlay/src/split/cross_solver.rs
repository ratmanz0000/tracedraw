use crate::geom::x_segment::XSegment;
use core::marker::PhantomData;
use i_float::int::number::int::IntNumber;
use i_float::int::number::product_uint::UIntProduct;
use i_float::int::number::uint::UIntNumber;
use i_float::int::number::wide_int::WideIntNumber;
use i_float::int::point::IntPoint;
use i_float::triangle::Triangle;

pub(super) type CollinearMask = u8;

pub(super) trait EndMask {
    fn is_target_a(&self) -> bool;
    fn is_target_b(&self) -> bool;
    fn is_other_a(&self) -> bool;
    fn is_other_b(&self) -> bool;

    fn new(target_a: bool, target_b: bool, other_a: bool, other_b: bool) -> Self;
}

const TARGET_A: u8 = 0b0001;
const TARGET_B: u8 = 0b0010;
const OTHER_A: u8 = 0b0100;
const OTHER_B: u8 = 0b1000;

impl EndMask for CollinearMask {
    #[inline(always)]
    fn is_target_a(&self) -> bool {
        self & TARGET_A == TARGET_A
    }

    #[inline(always)]
    fn is_target_b(&self) -> bool {
        self & TARGET_B == TARGET_B
    }

    #[inline(always)]
    fn is_other_a(&self) -> bool {
        self & OTHER_A == OTHER_A
    }

    #[inline(always)]
    fn is_other_b(&self) -> bool {
        self & OTHER_B == OTHER_B
    }

    #[inline(always)]
    fn new(target_a: bool, target_b: bool, other_a: bool, other_b: bool) -> Self {
        let a0 = target_a as u8;
        let b0 = (target_b as u8) << 1;
        let a1 = (other_a as u8) << 2;
        let b1 = (other_b as u8) << 3;

        a0 | b0 | a1 | b1
    }
}

pub(super) struct CrossResult<I: IntNumber> {
    pub(super) point: IntPoint<I>,
    pub(super) cross_type: CrossType,
    pub(super) is_round: bool,
}

pub(super) enum CrossType {
    Pure,
    TargetEnd,
    OtherEnd,
    Overlay,
}

pub(super) struct CrossSolver<I: IntNumber> {
    phantom_data: PhantomData<I>,
}

impl<I: IntNumber> CrossSolver<I> {
    pub(super) fn cross(
        target: &XSegment<I>,
        other: &XSegment<I>,
        radius_squared: I::WideUInt,
    ) -> Option<CrossResult<I>> {
        let a0b0a1 = Triangle::clock_direction(target.a, target.b, other.a);
        let a0b0b1 = Triangle::clock_direction(target.a, target.b, other.b);

        let a1b1a0 = Triangle::clock_direction(other.a, other.b, target.a);
        let a1b1b0 = Triangle::clock_direction(other.a, other.b, target.b);

        let one = I::Wide::ONE;

        let s =
            (one & (a0b0a1 + one)) + (one & (a0b0b1 + one)) + (one & (a1b1a0 + one)) + (one & (a1b1b0 + one));

        if s == I::Wide::FOUR {
            return Some(CrossResult {
                point: IntPoint::ZERO,
                cross_type: CrossType::Overlay,
                is_round: false,
            });
        }

        let is_not_cross = a0b0a1 == a0b0b1 || a1b1a0 == a1b1b0;

        if s > I::Wide::ONE || is_not_cross {
            return None;
        }

        if s != I::Wide::ZERO {
            return if a0b0a1 == I::Wide::ZERO {
                Some(CrossResult {
                    point: other.a,
                    cross_type: CrossType::OtherEnd,
                    is_round: false,
                })
            } else if a0b0b1 == I::Wide::ZERO {
                Some(CrossResult {
                    point: other.b,
                    cross_type: CrossType::OtherEnd,
                    is_round: false,
                })
            } else if a1b1a0 == I::Wide::ZERO {
                Some(CrossResult {
                    point: target.a,
                    cross_type: CrossType::TargetEnd,
                    is_round: false,
                })
            } else {
                Some(CrossResult {
                    point: target.b,
                    cross_type: CrossType::TargetEnd,
                    is_round: false,
                })
            };
        }

        Self::middle_cross(target, other, radius_squared)
    }

    pub(super) fn collinear(target: &XSegment<I>, other: &XSegment<I>) -> CollinearMask {
        let a0 = target.a;
        let b0 = target.b;
        let a1 = other.a;
        let b1 = other.b;

        let v1 = b1 - a1;

        let aa0 = (a0 - a1).dot_product(v1).signum();
        let ab0 = (a0 - b1).dot_product(v1).signum();
        let ba0 = (b0 - a1).dot_product(v1).signum();
        let bb0 = (b0 - b1).dot_product(v1).signum();

        let aa1 = -aa0;
        let ab1 = -ba0;
        let ba1 = -ab0;
        let bb1 = -bb0;

        let is_target_a = aa0 == -ab0 && aa0 != I::Wide::ZERO;
        let is_target_b = ba0 == -bb0 && ba0 != I::Wide::ZERO;

        let is_other_a = aa1 == -ab1 && aa1 != I::Wide::ZERO;
        let is_other_b = ba1 == -bb1 && ba1 != I::Wide::ZERO;

        CollinearMask::new(is_target_a, is_target_b, is_other_a, is_other_b)
    }

    fn middle_cross(
        target: &XSegment<I>,
        other: &XSegment<I>,
        radius_squared: I::WideUInt,
    ) -> Option<CrossResult<I>> {
        let p = CrossSolver::cross_point(target, other);

        if Triangle::is_line(target.a, p, target.b) && Triangle::is_line(other.a, p, other.b) {
            return Some(CrossResult {
                point: p,
                cross_type: CrossType::Pure,
                is_round: false,
            });
        }

        // Rounding can bring the crossing close to an endpoint.
        // snap to nearest end with r (1^2 + 1^2 == 2)

        let ra0 = target.a.sqr_distance(p);
        let rb0 = target.b.sqr_distance(p);

        let ra1 = other.a.sqr_distance(p);
        let rb1 = other.b.sqr_distance(p);

        if ra0 <= radius_squared || ra1 <= radius_squared || rb0 <= radius_squared || rb1 <= radius_squared {
            let r0 = ra0.min(rb0);
            let r1 = ra1.min(rb1);

            // Resolve equidistant snap candidates independently of caller order.
            if r0 < r1 || (r0 == r1 && target.a < other.a) {
                let p = if ra0 < rb0 { target.a } else { target.b };
                // ignore if it's a clean point
                if Triangle::is_not_line(other.a, p, other.b) {
                    return Some(CrossResult {
                        point: p,
                        cross_type: CrossType::TargetEnd,
                        is_round: true,
                    });
                }
            } else {
                let p = if ra1 < rb1 { other.a } else { other.b };

                // ignore if it's a clean point
                if Triangle::is_not_line(target.a, p, target.b) {
                    return Some(CrossResult {
                        point: p,
                        cross_type: CrossType::OtherEnd,
                        is_round: true,
                    });
                }
            }
        }

        Some(CrossResult {
            point: p,
            cross_type: CrossType::Pure,
            is_round: true,
        })
    }

    fn cross_point(target: &XSegment<I>, other: &XSegment<I>) -> IntPoint<I> {
        // A proper crossing has distinct starts. Prefer an axis as the
        // anchor, otherwise use a stable origin for exact half-grid ties.
        let av = target.a.x == target.b.x;
        let ah = target.a.y == target.b.y;
        let bv = other.a.x == other.b.x;
        let bh = other.a.y == other.b.y;
        if av && bh {
            return IntPoint::new(target.a.x, other.a.y);
        }
        if ah && bv {
            return IntPoint::new(other.a.x, target.a.y);
        }
        let (target, other) = if bv || bh || (!av && !ah && other.a < target.a) {
            (other, target)
        } else {
            (target, other)
        };
        // edges are not parallel
        // Input coordinates follow the N-bit range documented in core::integer.
        // Coordinate differences are at most I::MAX in magnitude; sums and
        // differences of two products fit in I::Wide. The intersection remains
        // within the segment bounds, including after integer rounding.

        // Classic approach:

        // let dxA = a0.x - a1.x
        // let dyB = b0.y - b1.y
        // let dyA = a0.y - a1.y
        // let dxB = b0.x - b1.x
        //
        // let xyA = a0.x * a1.y - a0.y * a1.x
        // let xyB = b0.x * b1.y - b0.y * b1.x
        //
        // overflow is possible!
        // let kx = xyA * dxB - dxA * xyB
        //
        // overflow is possible!
        // let ky = xyA * dyB - dyA * xyB
        //
        // let divider = dxA * dyB - dyA * dxB
        //
        // let x = kx / divider
        // let y = ky / divider
        //
        // return IntPoint(x, y)

        // offset approach
        // move all picture by -a0. Point a0 will be equal (0, 0)

        // move a0.x to 0
        // move all by a0.x
        let a0x = target.a.x.to_wide();
        let a0y = target.a.y.to_wide();

        let a1x = target.b.x.to_wide() - a0x;
        let b0x = other.a.x.to_wide() - a0x;
        let b1x = other.b.x.to_wide() - a0x;

        // move a0.y to 0
        // move all by a0.y
        let a1y = target.b.y.to_wide() - a0y;
        let b0y = other.a.y.to_wide() - a0y;
        let b1y = other.b.y.to_wide() - a0y;

        let dy_b = b0y - b1y;
        let dx_b = b0x - b1x;

        // let xyA = 0
        let xy_b = b0x * b1y - b0y * b1x;

        let x0: I::Wide;
        let y0: I::Wide;

        // a1y and a1x cannot be zero simultaneously, because we will get edge a0<>a1 zero length and it is impossible

        // Along a sorted axis the displacement is positive. The determinant
        // fits in Wide and the half-divisor fits in the remaining headroom
        // for an axis crossing (one segment length times one coordinate delta).
        let nearest = |d: I::Wide| {
            let divisor = d.unsigned_abs();
            I::Wide::from_uint((xy_b.unsigned_abs() + (divisor >> 1)) / divisor)
        };
        if a1x == I::Wide::ZERO {
            // dxB is not zero because it will be parallel case and it's impossible
            x0 = I::Wide::ZERO;
            y0 = nearest(dx_b);
        } else if a1y == I::Wide::ZERO {
            // dyB is not zero because it will be parallel case and it's impossible
            y0 = I::Wide::ZERO;
            x0 = nearest(dy_b);
        } else {
            // divider
            let div = a1y * dx_b - a1x * dy_b;

            // calculate result sign
            let s = div.signum() * xy_b.signum();
            let sx = a1x.signum() * s;
            let sy = a1y.signum() * s;

            let (ux, uy) = Self::rounded_offsets(
                a1x.unsigned_abs(),
                a1y.unsigned_abs(),
                xy_b.unsigned_abs(),
                div.unsigned_abs(),
            );

            x0 = sx * I::Wide::from_uint(ux);
            y0 = sy * I::Wide::from_uint(uy);
        }

        let x = I::from_wide(x0 + a0x);
        let y = I::from_wide(y0 + a0y);

        IntPoint::new(x, y)
    }

    // A proper crossing has 0 < n < d. Both offsets use the same exact
    // parameter and round halves away from the canonical anchor.
    #[inline(always)]
    fn rounded_offsets(
        x: I::WideUInt,
        y: I::WideUInt,
        mut n: I::WideUInt,
        mut d: I::WideUInt,
    ) -> (I::WideUInt, I::WideUInt) {
        #[cfg(target_pointer_width = "64")]
        if I::BITS == 32 {
            // WideUInt is u64 here. A 31-bit delta times a determinant
            // below 2^63 plus half the divisor fits comfortably in u128.
            let numerator = n.to_usize() as u128;
            let divisor = d.to_usize() as u128;
            let scale = |a: I::WideUInt| {
                let q = (a.to_usize() as u128 * numerator + (divisor >> 1)) / divisor;
                I::WideUInt::from_u64(q as u64)
            };
            let u = scale(x);
            return (u, if x == y { u } else { scale(y) });
        }
        if I::BITS == 64 {
            // Binary scaling of coordinates often gives both determinants
            // a large common power of two. Remove it exactly before testing
            // the product width. Keep a spare bit for the rounding bias.
            let spare = x.max(y).leading_zeros() + n.leading_zeros();
            let shift = if spare > 128 {
                0
            } else {
                let common = n | d;
                (common & I::WideUInt::ZERO.wrapping_sub(common)).ilog2()
            };
            if spare + shift > 128 {
                n = n >> shift;
                d = d >> shift;
                let scale = |a: I::WideUInt| (a * n + (d >> 1)) / d;
                let u = scale(x);
                return (u, if x == y { u } else { scale(y) });
            }
        }
        let scale = |a| <I::WideUInt as UIntNumber>::Product::multiply(a, n).divide_with_rounding(d);
        let u = scale(x);
        (u, if x == y { u } else { scale(y) })
    }
}

#[cfg(test)]
mod tests {
    use crate::geom::x_segment::XSegment;
    use crate::split::cross_solver::{CrossSolver, CrossType};
    use i_float::int::point::IntPoint;

    #[test]
    fn native_offsets_match_wide_product() {
        use i_float::int::number::{product_uint::UIntProduct, uint::UIntNumber};
        let mut state = 91737u128;
        let mut next = || {
            state ^= state << 23;
            state ^= state >> 17;
            state ^= state << 26;
            state
        };
        for i in 0..50000 {
            let d = ((next() >> 65) as u64).max(2);
            let n = 1 + next() as u64 % (d - 1);
            let x = next() as u64 >> 33;
            let y = if i % 5 == 0 { x } else { next() as u64 >> 33 };
            let old = |a| <u64 as UIntNumber>::Product::multiply(a, n).divide_with_rounding(d);
            assert_eq!(CrossSolver::<i32>::rounded_offsets(x, y, n, d), (old(x), old(y)));
            let d = (next() >> 1).max(2);
            let n = 1 + next() % (d - 1);
            let (n, d) = match i % 4 {
                0 => (n, d),
                1 => (3 << 112, 8 << 112),
                2 => ((1 << 63) - 1, 1 << 64),
                _ => (1, 2),
            };
            let x = next() >> 65;
            let y = if i % 5 == 0 { x } else { next() >> 65 };
            let old = |a| <u128 as UIntNumber>::Product::multiply(a, n).divide_with_rounding(d);
            assert_eq!(CrossSolver::<i64>::rounded_offsets(x, y, n, d), (old(x), old(y)));
        }
    }

    #[test]
    fn crossing_is_symmetric_including_axis_and_snap_ties() {
        let edge = |x, y, u, v| XSegment::new(IntPoint::new(x, y), IntPoint::new(u, v));
        for (a, b, expected) in [
            (
                edge(0, 0, 10000, 0),
                edge(2867, 300, 4667, -82),
                IntPoint::new(4281, 0),
            ),
            (
                edge(0, 0, 0, 10000),
                edge(-876, 7901, 332, 2815),
                IntPoint::new(0, 4213),
            ),
            (edge(-10, -2, 10, -2), edge(-4, -5, -3, 1), IntPoint::new(-3, -2)),
            (edge(0, 0, 5, 5), edge(0, 5, 5, 0), IntPoint::new(3, 3)),
        ] {
            assert_eq!(CrossSolver::cross_point(&a, &b), expected);
            assert_eq!(CrossSolver::cross_point(&b, &a), expected);
        }
        let a = edge(-1, 0, 5, 1);
        let b = edge(0, -1, 1, 5);
        let ab = CrossSolver::cross(&a, &b, 1).unwrap();
        let ba = CrossSolver::cross(&b, &a, 1).unwrap();
        assert_eq!(ab.point, ba.point);
        assert_eq!(ab.point, a.a);
        assert!(matches!(ab.cross_type, CrossType::TargetEnd));
        assert!(matches!(ba.cross_type, CrossType::OtherEnd));
    }

    #[test]
    fn snapping_compares_squared_distance_directly_with_the_threshold() {
        let target = XSegment::new(IntPoint::new(0, 0), IntPoint::new(5, 5));
        let other = XSegment::new(IntPoint::new(0, 3), IntPoint::new(5, -2));
        // The rounded crossing is (2, 2). Its nearest endpoint is (0, 3),
        // at squared distance 5. A threshold of 4 must not be squared again.
        let crossing = CrossSolver::cross(&target, &other, 4).unwrap();
        assert!(matches!(crossing.cross_type, CrossType::Pure));
        assert_eq!(crossing.point, IntPoint::new(2, 2));
        let snapped = CrossSolver::cross(&target, &other, 5).unwrap();
        assert!(matches!(snapped.cross_type, CrossType::OtherEnd));
        assert_eq!(snapped.point, other.a);
    }

    #[test]
    fn boundary_crossings_match_exact_rational_coordinates() {
        use crate::core::integer::OverlayInt;

        fn check<I: OverlayInt + TryFrom<i64> + Into<i64> + core::fmt::Debug>() {
            let hi = (1_i64 << (I::BITS - 2)) - 1;
            let lo = -hi - 1;
            let ys = [lo, lo + 1, lo + 2, -1, 0, 1, hi - 1, hi];
            let point = |x, y| IntPoint::new(I::try_from(x).ok().unwrap(), I::try_from(y).ok().unwrap());
            for a0 in ys {
                for a1 in ys {
                    for b0 in ys {
                        for b1 in ys {
                            // Strictly intersecting segments with the same x interval.
                            // Their intersection parameter is t = n / d. Unlike the
                            // general determinant formula, this oracle fits in i128
                            // even for i64 coordinates and needs no UIntProduct.
                            let n = b0 as i128 - a0 as i128;
                            let d = (a1 as i128 - a0 as i128) - (b1 as i128 - b0 as i128);
                            if n == 0 || d == 0 || n.signum() != d.signum() || n.abs() >= d.abs() {
                                continue;
                            }
                            let round = |delta: i128| {
                                let product = delta * n.abs();
                                let q = (product.abs() + d.abs() / 2) / d.abs();
                                q * product.signum()
                            };
                            let expected_x = lo as i128 + round(hi as i128 - lo as i128);
                            // At an exact half, round away from the canonical origin.
                            let expected_y = if b0 < a0 {
                                b0 as i128 + round(b1 as i128 - b0 as i128)
                            } else {
                                a0 as i128 + round(a1 as i128 - a0 as i128)
                            };
                            let a = XSegment {
                                a: point(lo, a0),
                                b: point(hi, a1),
                            };
                            let b = XSegment {
                                a: point(lo, b0),
                                b: point(hi, b1),
                            };
                            let result = CrossSolver::<I>::cross_point(&a, &b);
                            assert_eq!(result, CrossSolver::<I>::cross_point(&b, &a));
                            assert_eq!(
                                [result.x.into(), result.y.into()],
                                [expected_x as i64, expected_y as i64],
                                "{}: {a0}, {a1}, {b0}, {b1}",
                                core::any::type_name::<I>()
                            );
                        }
                    }
                }
            }
        }
        check::<i16>();
        check::<i32>();
        check::<i64>();
    }

    impl XSegment<i32> {
        fn new(a: IntPoint, b: IntPoint) -> Self {
            Self { a, b }
        }
    }

    #[test]
    fn test_simple_cross() {
        let s: i32 = 1024;

        let ea = XSegment::new(IntPoint::new(-s, 0), IntPoint::new(s, 0));
        let eb = XSegment::new(IntPoint::new(0, -s), IntPoint::new(0, s));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Pure => {
                assert_eq!(IntPoint::ZERO, result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_big_cross_1() {
        let s: i32 = 1_024_000_000;

        let ea = XSegment::new(IntPoint::new(-s, 0), IntPoint::new(s, 0));
        let eb = XSegment::new(IntPoint::new(0, -s), IntPoint::new(0, s));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Pure => {
                assert_eq!(IntPoint::ZERO, result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_big_cross_2() {
        let s: i32 = 1_024_000_000;

        let ea = XSegment::new(IntPoint::new(-s, 0), IntPoint::new(s, 0));
        let eb = XSegment::new(IntPoint::new(1024, -s), IntPoint::new(1024, s));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Pure => {
                assert_eq!(IntPoint::new(1024, 0), result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_big_cross_3() {
        let s: i32 = 1_024_000_000;
        let q: i32 = s / 2;

        let ea = XSegment::new(IntPoint::new(-s, -s), IntPoint::new(s, s));
        let eb = XSegment::new(IntPoint::new(q, -s), IntPoint::new(q, s));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Pure => {
                assert_eq!(IntPoint::new(512_000_000, 512_000_000), result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_left_end() {
        let s: i32 = 1_024_000_000;

        let ea = XSegment::new(IntPoint::new(-s, 0), IntPoint::new(s, 0));
        let eb = XSegment::new(IntPoint::new(-s, -s), IntPoint::new(-s, s));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::TargetEnd => {
                assert_eq!(IntPoint::new(-s, 0), result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_right_end() {
        let s: i32 = 1_024_000_000;

        let ea = XSegment::new(IntPoint::new(-s, 0), IntPoint::new(s, 0));
        let eb = XSegment::new(IntPoint::new(s, -s), IntPoint::new(s, s));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::TargetEnd => {
                assert_eq!(IntPoint::new(s, 0), result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_left_top() {
        let s: i32 = 1_024_000_000;

        let ea = XSegment::new(IntPoint::new(-s, s), IntPoint::new(s, s));
        let eb = XSegment::new(IntPoint::new(-s, s), IntPoint::new(-s, -s));

        let result = CrossSolver::cross(&ea, &eb, 2);
        debug_assert!(result.is_none());
    }

    #[test]
    fn test_real_case_1() {
        let ea = XSegment::new(IntPoint::new(7256, -14637), IntPoint::new(7454, -15045));
        let eb = XSegment::new(IntPoint::new(7343, -14833), IntPoint::new(7506, -15144));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Pure => {}
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_real_case_2() {
        let ea = XSegment::new(IntPoint::new(-8555798, -1599355), IntPoint::new(-1024000, 0));
        let eb = XSegment::new(IntPoint::new(-8571363, 1513719), IntPoint::new(-1023948, -10239));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Pure => {
                assert_eq!(IntPoint::new(-1048691, -5243), result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_real_case_3() {
        let ea = XSegment::new(IntPoint::new(-8555798, -1599355), IntPoint::new(513224, -5243));
        let eb = XSegment::new(IntPoint::new(-8555798, -1599355), IntPoint::new(513224, -5243));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Overlay => {
                assert_eq!(IntPoint::ZERO, result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_real_case_4() {
        let ea = XSegment::new(
            IntPoint::new(-276659431, 380789039),
            IntPoint::new(-221915258, 435533212),
        );
        let eb = XSegment::new(
            IntPoint::new(-276659432, 380789038),
            IntPoint::new(-276659430, 380789040),
        );

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Overlay => {
                assert_eq!(IntPoint::ZERO, result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }

    #[test]
    fn test_penetration() {
        let s: i32 = 1024;

        let ea = XSegment::new(IntPoint::new(-s, 0), IntPoint::new(s / 2, 0));
        let eb = XSegment::new(IntPoint::new(0, 0), IntPoint::new(s, 0));

        let result = CrossSolver::cross(&ea, &eb, 2).unwrap();

        match result.cross_type {
            CrossType::Overlay => {
                assert_eq!(IntPoint::ZERO, result.point);
            }
            _ => {
                panic!("Fail cross result");
            }
        }
    }
}
