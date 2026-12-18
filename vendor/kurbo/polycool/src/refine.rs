//! Compensated evaluation for clusters of stationary points.
use crate::Quintic;
use arrayvec::ArrayVec;

type Roots = ArrayVec<f64, 5>;

// Retain the rounding residual of each product and sum, including when
// constructing derivatives. A rounded derivative can split a multiple root.
#[derive(Clone, Copy)]
struct Pair(f64, f64);

impl Pair {
    fn sum(a: f64, b: f64) -> Self {
        let s = a + b;
        let v = s - a;
        Self(s, (a - (s - v)) + (b - v))
    }

    fn times(self, x: f64) -> Self {
        let product = self.0 * x;
        #[cfg(all(feature = "std", target_feature = "fma"))]
        let residual = self.0.mul_add(x, -product);
        #[cfg(not(all(feature = "std", target_feature = "fma")))]
        let residual = {
            // Dekker split avoids a software FMA. The input limits leave
            // room for the splitter and all five derivative levels.
            fn split(x: f64) -> (f64, f64) {
                let t = 134_217_729. * x;
                let high = t - (t - x);
                (high, x - high)
            }
            let (a, b) = split(self.0);
            let (u, v) = split(x);
            ((a * u - product + b * u) + a * v) + b * v
        };
        Self::sum(product, residual + self.1 * x)
    }

    fn plus(self, other: Self) -> Self {
        let Self(s, r) = Self::sum(self.0, other.0);
        Self::sum(s, r + (self.1 + other.1))
    }
}

fn eval(c: &[Pair], x: f64) -> f64 {
    c.iter()
        .rev()
        .fold(Pair(0., 0.), |v, &a| v.times(x).plus(a))
        .0
}

// Bisection only needs a sign. Pay for compensation near cancellation.
fn sign_value(c: &[Pair], x: f64) -> f64 {
    let mut y = 0.;
    let mut bound = 0.;
    for a in c.iter().rev() {
        y = y * x + a.0;
        bound = bound * x.abs() + a.0.abs();
    }
    if y.abs() > 32. * f64::EPSILON * bound + f64::MIN_POSITIVE {
        y
    } else {
        eval(c, x)
    }
}

fn isolate(c: &[Pair], lo: f64, hi: f64) -> Option<Roots> {
    let mut out = Roots::new();
    if c.len() <= 1 {
        return Some(out);
    }
    let mut derivative = [Pair(0., 0.); 5];
    for (i, (d, a)) in derivative.iter_mut().zip(c.iter().skip(1)).enumerate() {
        *d = a.times((i + 1) as f64);
    }
    let critical = isolate(&derivative[..c.len() - 1], lo, hi)?;
    let mut left = lo;
    let mut fl = eval(c, lo);
    if fl == 0. {
        out.push(lo);
    }
    for right in critical
        .into_iter()
        .filter(|&t| t > lo && t < hi)
        .chain([hi])
    {
        let mut fr = eval(c, right);
        if right != hi {
            // At a stationary point the argument error enters quadratically.
            // Use the local term magnitudes, not a fixed absolute tolerance.
            let magnitude = c.iter().rev().fold(0., |v, a| v * right.abs() + a.0.abs());
            if fr.abs() <= 32. * f64::EPSILON * f64::EPSILON * magnitude {
                fr = 0.;
            }
        }
        if fr == 0. {
            out.try_push(right).ok()?;
        } else if fl != 0. && (fl < 0.) != (fr < 0.) {
            let (mut a, mut b) = (left, right);
            loop {
                let mid = a + (b - a) * 0.5;
                if mid == a || mid == b {
                    out.try_push(mid).ok()?;
                    break;
                }
                let fm = sign_value(c, mid);
                if fm == 0. {
                    out.try_push(mid).ok()?;
                    break;
                }
                if (fm < 0.) == (fl < 0.) {
                    a = mid;
                } else {
                    b = mid;
                }
            }
        }
        left = right;
        fl = fr;
    }
    Some(out)
}

impl Quintic {
    /// Resolve distinct roots, including tangencies, on a bounded interval.
    /// This slower path uses compensated arithmetic on the stored coefficients.
    /// Near-coincident roots below the evaluation noise may be merged.
    /// Returns None for the zero polynomial, nonfinite inputs, intervals
    /// outside [-2, 2] or unsupported coefficient scales.
    pub fn refined_roots(&self, lo: f64, hi: f64) -> Option<ArrayVec<f64, 5>> {
        if !(lo >= -2. && lo < hi && hi <= 2.)
            || !self.is_finite()
            || !(1e-200..=1e200).contains(&self.max_abs_coefficient())
        {
            return None;
        }
        let n = self.coeffs.iter().rposition(|&x| x != 0.)?;
        isolate(&self.coeffs.map(|x| Pair(x, 0.))[..=n], lo, hi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clusters_and_multiplicities() {
        let h = 1. / 65536.;
        for i in 1..=1024 {
            let a = f64::from(i) / 2048. + 0.25;
            // Dyadic factors chosen so all coefficients fit in 53 bits.
            for factors in [
                [0.125, a - h, a + h, 0.875, 1.5],
                [0.125, a, a, 0.875, 1.5],
                [0.125, a, a, a, 0.875],
                [a, a, a, a, 0.875],
                [a; 5],
                [0.125, a - h, a, a + h, 0.875],
            ] {
                let mut c = [1., 0., 0., 0., 0., 0.];
                for t in factors {
                    for j in (1..6).rev() {
                        c[j] = c[j - 1] - t * c[j];
                    }
                    c[0] *= -t;
                }
                let mut expected = factors.to_vec();
                expected.dedup();
                expected.retain(|&x| x <= 1.);
                let roots = Quintic::new(c).refined_roots(0., 1.).unwrap();
                assert_eq!(roots.len(), expected.len());
                for (root, target) in roots.into_iter().zip(expected) {
                    assert!((root - target).abs() <= 1e-13);
                }
            }
        }
    }

    #[test]
    fn rounded_coefficients_from_seed_9d8f8c2500010000() {
        let p = Quintic::new([
            0.38090981047145084,
            2.3104096033025954,
            5.605116657286155,
            6.798603544064187,
            4.122822811230479,
            1.,
        ]);
        let roots = p.refined_roots(-2., 2.).unwrap();
        // Bisection using integer-scaled binary coefficients.
        assert!((roots.last().unwrap() + 0.7973284376571907).abs() < 1e-14);
        assert!(p.refined_roots(0., 1.).unwrap().is_empty());
    }

    #[test]
    fn boundaries_and_near_misses() {
        let p = Quintic::new([0., 0., 1., -2., 1., 0.]);
        assert_eq!(p.refined_roots(0., 1.).unwrap().as_slice(), &[0., 1.]);
        let miss = Quintic::new([0.25 + f64::EPSILON, -1., 1., 0., 0., 0.]);
        assert!(miss.refined_roots(0., 1.).unwrap().is_empty());
        assert!(p.refined_roots(1., 0.).is_none());
        assert!(p.refined_roots(f64::NAN, 1.).is_none());
        assert!(Quintic::new([0.; 6]).refined_roots(0., 1.).is_none());
        assert!(
            Quintic::new([f64::INFINITY; 6])
                .refined_roots(0., 1.)
                .is_none()
        );
    }
}
