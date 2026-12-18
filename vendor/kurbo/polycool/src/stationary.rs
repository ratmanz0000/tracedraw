use crate::Quintic;
use arrayvec::ArrayVec;

impl Quintic {
    /// Find stationary parameters of squared distance on the unit interval.
    /// Strictly increasing polynomials need only one bracket.
    #[inline]
    pub fn stationary_roots(&self, accuracy: f64) -> ArrayVec<f64, 5> {
        let [a, b, c, d, e, f] = self.coeffs;
        // Twice the second Bernstein coefficient of the derivative.
        // A nonpositive value already fails the guarded test below.
        // This is common on loops. Avoid computing the scale in that case.
        if 2.0 * b + c <= 0.0 {
            return self.roots_between(0.0, 1.0, accuracy);
        }
        // Check all five coefficients with a margin for rounding.
        let scale = b.abs() + c.abs() + d.abs() + e.abs() + f.abs();
        let guard = 128.0 * f64::EPSILON * scale + f64::MIN_POSITIVE;
        if b > guard
            && 2.0 * b + c > guard
            && 2.0 * (b + c) + d > guard
            && 2.0 * b + 3.0 * (c + d) + 2.0 * e > guard
            && b + 2.0 * c + 3.0 * d + 4.0 * e + 5.0 * f > guard
            && scale < f64::MAX / 16.0
            && a.abs() < f64::MAX / 2.0
        {
            let end = self.eval(1.0);
            let mut roots = ArrayVec::new();
            if a < 0.0 && end >= 0.0 {
                let deriv = self.deriv();
                roots.push(crate::yuksel::find_root(
                    |t| self.eval(t),
                    |t| deriv.eval(t),
                    0.0,
                    1.0,
                    a,
                    end,
                    accuracy,
                ));
            }
            return roots;
        }
        self.roots_between(0.0, 1.0, accuracy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn increasing_quintic_matches_full_solver() {
        for a in [-4., -2., -0.53125, 0., 1.] {
            let p = Quintic::new([a, 1., 0., 0., 0., 1.]);
            assert_eq!(p.stationary_roots(1e-12), p.roots_between(0., 1., 1e-12));
        }
        let p = Quintic::new([-0.53125, 1., 0., 0., 0., 1.]);
        assert_eq!(&p.stationary_roots(1e-12)[..], &[0.5]);
    }

    #[test]
    fn five_separated_stationary_points() {
        // Product of (8t - k) for k = 1, 2, 4, 6, 7.
        let mut coefficients = [1., 0., 0., 0., 0., 0.];
        let factors = [1., 2., 4., 6., 7.];
        for k in factors {
            for j in (1..6).rev() {
                coefficients[j] = 8. * coefficients[j - 1] - k * coefficients[j];
            }
            coefficients[0] *= -k;
        }
        let roots = Quintic::new(coefficients).stationary_roots(1e-10);
        assert_eq!(roots.len(), factors.len());
        for (t, k) in roots.into_iter().zip(factors) {
            assert!((t - k / 8.).abs() <= 1e-10);
        }
    }

    #[test]
    fn ambiguous_derivatives_preserve_brackets() {
        for c in [
            [0.; 6],
            [-0.125, 0.75, -1.5, 1., 0., 0.],
            [-0.08, 0.66, -1.5, 1., 0., 0.],
            [0., 1., -2., 1., 0., 0.],
            [-1e-310, 2e-310, 0., 0., 0., 0.],
            [-1., 1., -1., 1., -1., 1.],
        ] {
            let p = Quintic::new(c);
            assert_eq!(p.stationary_roots(1e-9), p.roots_between(0., 1., 1e-9));
        }
    }
}
