# polycool

This copy of PolyCool 0.4.0 ships with Kurbo Extreme. It adds
`Quintic::stationary_roots` for cubic nearest-point queries on [0, 1].
The original general-purpose solver remains available through `roots_between`.

For closely spaced roots and tangencies, call `Quintic::refined_roots(lo, hi)`.
It returns distinct candidates in ascending order, including endpoints.
Use a nonempty interval within [-2, 2] and finite coefficients with a maximum
absolute value between 1e-200 and 1e200. Unsupported inputs return `None`.
See [numerical limits and tests](../EXTREME.md#clustered-and-repeated-roots).

**Polynomial root-finding in Rust**

[![dependency status](https://deps.rs/repo/github/linebender/polycool/status.svg)](https://deps.rs/repo/github/linebender/polycool)
[![Apache 2.0 or MIT license.](https://img.shields.io/badge/license-Apache--2.0_OR_MIT-blue.svg)](#license)
[![Build status](https://github.com/linebender/kurbo/workflows/CI/badge.svg)](https://github.com/linebender/kurbo/actions)
[![Crates.io](https://img.shields.io/crates/v/polycool.svg)](https://crates.io/crates/polycool)
[![Docs](https://docs.rs/polycool/badge.svg)](https://docs.rs/polycool)

A small rust crate for numerically finding roots of low-degree polynomials.

```rust
use polycool::Poly;

// The polynomial x^3 - 6x^2 + 11x - 6
let p = Poly::new([-6.0, 11.0, -6.0, 1.0]);

dbg!(p.roots_between(-10.0, 10.0, 1e-6));
// [0.9999999999999996, 2.0000000000000018, 2.9999999999999982]
```

Currently, we implement [Yuksel's] iterative solver for finding roots within a
given interval to a specified target accuracy.


[Yuksel's]: https://www.cemyuksel.com/research/polynomials/
