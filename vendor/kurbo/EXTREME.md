# Kurbo Extreme geometry experiment

## Wide Grid

Use `batch.wide_grid(width)` to index measured bounds for repeated searches.
The index borrows the boxes and keeps the batch unchanged. Existing
`visibility_masks` and `visible_indices` still work without this index.

```rust
use kurbo::{CubicBatch, Rect};

fn search(batch: &CubicBatch, width: usize, windows: &[Rect]) -> Option<Vec<Vec<usize>>> {
    let grid = batch.wide_grid(width)?;
    let mut ids = Vec::new();
    let mut results = Vec::new();
    for &window in windows {
        grid.query(window, &mut ids);
        results.push(ids.clone());
    }
    Some(results)
}
```

For editable data use `WideGrid::from_vec(width, boxes)` to transfer an
owned vector, or `WideGrid::build(width, &boxes)` to borrow one.
`replace(id, rect)` and `replace_many(&[(id, rect)])` update the index only.
They do not recompute curve extrema, lengths or the original batch.
Invalid inputs reject the whole edit before mutation. Repeated IDs are
processed in order. Each affected short-box parent is retuned once per
batch. Rebuild to add or delete IDs.

With std, a borrowed grid records sparse changes in a tree and uses a
one-bit-per-ID mask to select changed entries. The tree is folded into an
owned vector at max(256, floor(N/8)) distinct edits. Use `bound(id)` for a
single current rectangle. Calling `bounds()` with outstanding changes
materializes a contiguous snapshot. The next edit reuses that allocation.
Without std the first actual change still copies the borrowed slice.

The width hint describes a square starting at zero in the same coordinates
as the boxes. The grid clamps this hint to 1 through 4096. Geometry outside
the square stays searchable but crowded edge cells can slow queries. Empty
inputs work. Construction returns None for non-finite or inverted bounds
or more than 16,777,216 entries. In these cases keep using the batch.

Short boxes use an 8-unit parent and a single packed anchor. Density and
box widths control local subdivision into 1, 2 or 4-unit children. Longer
boxes start at step 32. Each level doubles the step until at most 16 cells
are needed. Thin crossings may use one or two horizontal or vertical strips.
Each reference carries four packed 7-bit edge bins. Bin ties require exact
testing. The unique reporting cell starts at the coordinate-wise maximum
of the two starting cell indices. Two flags per reference encode whether
the object also occupies the previous cell on each axis.

Query results are inclusive bounding-box candidates in ascending input order.
They can include curves that miss the window. Expand windows for strokes and
effects. Queries normalize inverted windows and return all IDs on non-finite
windows. Reuse the output vector to reduce allocations. A conservative
envelope handles full and disjoint windows directly. Partial windows use
sorting for sparse results or a temporary bitmap for dense output.

### Sparse edit benchmark

The synthetic 4096-square scene contains one million boxes, 10% of them
3584 by 4 or 4 by 3584. Each release run uses three builds, 65 individual
edits and 64 small windows checked against a scan. The table reports the
median of three runs per variant. Timings exclude the final bounds snapshot.
The baseline used the previous overflow list. These results do not predict
frame times or speedups on shorter curves.

| Operation | Previous | Hierarchy and delta |
|---|---:|---:|
| Build, ms | 139.19 | 147.98 |
| First edit of borrowed data, us | 4935.9 | 48.0 |
| Following 64 individual edits, us | 48.8 | 37.6 |
| Small lookup, us | 899.7 | 2.7 |

The ownership rule is related to [two-layer spatial partitioning](https://arxiv.org/abs/2307.09256).
The update design draws on [buffering changes](https://doi.org/10.1080/13658816.2025.2607453)
and [batch updates](https://arxiv.org/abs/2601.05347). All queries retain
the original bounding-box contract.

## Bundled PolyCool 0.4.0

The local [PolyCool fork](polycool/) contains the upstream solver and an
additional [unit-interval quintic method](polycool/src/stationary.rs).
For a cubic B and query P, the stationary polynomial is (B - P) dot B'.
If all five Bernstein coefficients of its derivative are safely positive,
the polynomial increases throughout [0, 1]. Its endpoint signs then suffice
to select zero or one bracket for the original safeguarded Newton iteration.
Uncertain signs and other shapes use the full recursive solver. Both paths
keep ArrayVec storage. The general roots_between API is unchanged.

From this directory run `cargo test --manifest-path polycool/Cargo.toml --lib`,
`cargo test --features serde --lib` and
`cargo run --release --features serde --example nearest_extreme`.

Median ns per query over ten alternating runs on Windows, Rust 1.97.0,
one release codegen unit, ArrayVec 0.7.8 and accuracy 1e-9.

| Workload | Previous Extreme | Bundled solver |
| --- | ---: | ---: |
| Inside | 269.44 | 184.05 |
| Mixed | 79.13 | 60.29 |
| Random | 407.46 | 416.34 |
| Loop | 406.32 | 419.37 |

The outside workload bypasses both solvers. Random and loop queries showed
small slowdowns. On synthetic samples, 10 million polynomial comparisons
matched the general solver and 2 million cubic queries matched the previous
nearest parameters and squared distances. These comparisons check agreement,
not absolute accuracy.

### Early rejection and Newton iteration

For coefficients in ascending power order, the second Bernstein coefficient
of the derivative is b + c/2. If twice that value is nonpositive, the
positive-margin test must fail. Skip computing the margin in this case.
The Newton loop evaluates independent comparisons together, retaining the
original arithmetic and interval bounds.

The loop workload failed the second test on all 4096 inputs. Only 74 of
4096 random polynomials passed the full certificate when evaluated before
endpoint pruning. These counts depend on the input distribution.

With Rust 1.97.0 and ArrayVec 0.7.8, nine series of 33 alternating pairs
on one CPU core gave median previous/current time ratios of 1.012 for
random curves, 1.022 for loops, 1.025 for inside and 1.055 for mixed.
Outside queries bypass the solver (0.999). Some pairs reversed the small
gains. These are synthetic measurements, not performance guarantees.

### Clustered and repeated roots

Use `CubicBez::nearest_refined(point)` for difficult projections. It calls
`Quintic::refined_roots(0., 1.)` and always considers both endpoints.
The standard nearest query keeps the fast solver. The two methods share
coefficient construction and endpoint rejection, with compile-time dispatch.

The refined solver partitions at roots of successive derivatives. It
tracks rounding residuals in products and sums, including those in derivative
coefficients. Bisection uses ordinary Horner evaluation when the sign is
well separated from rounding error. At an interior critical point, a residual
within 32 times squared machine epsilon times the sum of absolute term
magnitudes counts as a tangency. This heuristic can merge close roots or
report a near miss as a root. It does not certify multiplicity.

The additional work can cost an order of magnitude on clustered inputs.
The synthetic test `clusters_and_multiplicities` covers 6144 dyadic
polynomials. The seed regression checks the root of the stored binary
coefficients. For seed 0x9d8f8c2500010000, coefficient rounding moves the
root by about 1.51e-10 from the generating factor. The original randomized
test still compares to that factor and can fail on this seed.

## Path bounds

The reference for the following comparisons is Kurbo 0.13.1 from crates.io.
This version includes both endpoints in running path bounds and skips derivative roots when the remaining control points are contained. Otherwise it evaluates all original extrema.

Run cargo test --features serde and cargo run --release --features serde --example bounds_extreme.
The example compares 10,000 paths against per-segment extrema and prints median nanoseconds per segment over nine samples for each synthetic workload. Run the same example against each baseline to compare.
Two upstream tests require debug assertions. For optimized tests use cargo test --release --lib --features serde --config profile.release.package.kurbo.debug-assertions=true.

One local run in ns per segment (stock / TraceDraw / experiment)

- Lines 3.60 / 3.59 / 2.21
- Quadratics 12.96 / 13.21 / 3.22
- Random cubics 57.34 / 58.27 / 4.58
- Wave 39.44 / 37.96 / 4.36
- Monotone 22.14 / 35.63 / 4.12
- Outward controls 53.05 / 53.16 / 55.12
- Short paths 47.35 / 47.68 / 44.43

The outward case can regress slightly. These are geometry microbenchmarks only.

## Affine batches

Use Affine::transform_rect_bboxes for a mutable slice under one transform.
Coefficient signs select the endpoints of each independent interval. Original
addition order is retained. Reversed rectangles and invalid bounds use the
scalar method. The scalar API remains unchanged.

Run cargo run --release --features serde --example affine_extreme.
Median ns per rectangle, 41 trials over 32768 ordered rectangles, scalar / batch.

- Zoom and reflection 8.322 / 5.530
- Rotation 8.743 / 5.664
- Shear 8.688 / 5.261

Single-rectangle trials with min/max and a diagonal branch were rejected after regressions.
Background https://gist.github.com/cmf028/81e8d3907035640ee0e3fdd69ada543f
Compiler background https://llvm.org/docs/Vectorizers.html


## Cubic segment and line intersections

PathSeg::intersect_line rejects cubics with all four signed Bernstein coefficients strictly on one side. A derivative margin protects the extended parameter interval. Other cases keep the existing solver. Background on convex hulls and Bernstein polynomials at https://www-sop.inria.fr/members/Laurent.Buse/GM/CAGD-Course-2026.pdf

Run cargo run --release --features serde --example intersect_extreme.
Median ns per query, 13 samples over 8192 cubics repeated 16 times.
Stock / previous Extreme / new Extreme

- Far 147.31 / 165.44 / 21.42
- Near 146.92 / 162.41 / 21.43
- Mixed 144.05 / 163.91 / 45.95
- Crossings 144.90 / 176.64 / 169.11
- Tangency 36.30 / 51.38 / 50.77
- Random 146.67 / 176.03 / 144.26

A separate differential run with 500000 queries matched the previous solver byte for byte. Crossings and tangencies remain slower than stock.


## Endpoint projection and exact degree reduction

For cubic nearest queries a strict supporting plane through either endpoint
certifies that endpoint as the closest point of the entire control hull.
Ambiguous cases retain the quintic solver. For line queries with zero
cubic coefficient the quadratic result is consumed directly.

Run cargo run --release --features serde --example nearest_extreme
and cargo run --release --features serde --example intersect_extreme.
Three alternating runs, median ns/query, stock / Extreme

- Nearest outside 134.05 / 6.65
- Nearest inside 248.10 / 244.57
- Nearest mixed 188.15 / 77.76
- Nearest random 434.40 / 391.45
- Nearest closed loop 393.16 / 400.01
- Intersection hits 77.44 / 84.68
- Tangency 17.63 / 17.96 (previous Extreme 23.12)
- Mixed intersections 82.17 / 26.11
- Random intersections 87.72 / 79.89

250000 nearest queries matched stock bitwise and 500000 intersection queries matched the prior TraceDraw solver. Synthetic inputs only.
Background on control polygons https://pureportal.coventry.ac.uk/en/publications/point-inversion-and-projection-for-nurbs-curve-and-surface-contro/


## Adaptive flattening

The flatten callback API is unchanged. Chord acceptance uses ordered projections and a bound on the perpendicular Bernstein polynomial. Cubics with bounded second differences can split at most four times per branch. Longer curves keep the existing approximation. Output vertices may change.

Run cargo run --release --features serde --example flatten_extreme and cargo run --release --features serde --example flatten_accuracy.
Median over three alternating runs. Time in ns per input curve, followed by total segments per 2048 curves. Stock / Extreme at tolerance 0.1.

- Flat quadratic 63.26 / 3.79, 2048 / 2048
- Flat cubic 206.75 / 5.36, 2161 / 2048
- Mixed 235.00 / 30.92, 4136 / 4678
- Bent 322.03 / 121.20, 10119 / 12546
- Random 420.20 / 178.11, 12760 / 15792
- Loops 562.65 / 554.66, 26624 / 26624

Accuracy workload samples 257 parameter values per curve on 16384 curves. On the 4096 bent cubics, stock exceeded tolerance 88 times, maximum 0.1266668393. Extreme had no observed violations and a maximum of 0.0996473794, using 22428 segments versus 18053. Sampled distances are not a global guarantee. Measure downstream rasterization before adopting.

Reviewed https://arxiv.org/abs/2509.15691 and https://raphlinus.github.io/graphics/curves/2019/12/23/flatten-quadbez.html . The FFT algorithm targets high degrees and is not used here.


## Winding queries

Shape::winding rejects control hulls outside the ray and counts fully crossed curves by endpoint signs. For repeated points, call let query = path.prepare_winding(); then query(point). Rebuild after path edits. The closure owns monotone pieces and adaptive bands with one u64 per 64 pieces per band (up to 64 bands).

Run cargo run --release --features serde --example winding_extreme. Six alternating runs. Median ns per query for stock / Extreme / prepared, then preparation ns and estimated break-even queries against Extreme scalar.

- 8 cubics 802.35 / 241 / 82.65, 1600, 11
- 512 lines 15598.85 / 10912.1 / 81.2, 79300, 8
- 512 quadratics 35366.8 / 7566.05 / 216.75, 155200, 22
- 512 cubics 82484 / 7390.25 / 260.2, 218700, 31
- 128 crossing cubics 28458.2 / 21436.75 / 3453.95, 57050, 4
- 4096 cubics 834860.95 / 59442.2 / 2556.2, 2564950, 46

The synthetic benchmark includes closure setup separately. Query timings depend on geometry, candidate density and hardware. A separate run compared 131072 boundary and random queries against the TraceDraw variant of Kurbo 0.13.1. All signed counts matched.
Related work https://arxiv.org/abs/2605.19200 concerns generalized winding numbers. Here the original integer ray convention is retained.


## Cubic arc length

CubicBez::arclen uses total variation at derivative roots for axis-aligned curves, a closed form for symmetric stationary midpoints and a chord/polygon enclosure for nearly straight segments. The adaptive Gauss-Legendre rule shares squared speeds with the error estimator.

Run cargo run --release --features serde --example arclen_extreme.
Eight alternating runs. Median ns per query in stock / Extreme pairs at 1e-4 and 1e-8 absolute tolerances.

- Straight 47.95 / 8.11 and 46.78 / 7.64
- Nearly straight 46.70 / 15.60 and 47.90 / 41.75
- Arch 101.52 / 96.75 and 170.36 / 172.05
- Random 257.94 / 237.60 and 427.47 / 428.61
- Loop 172.63 / 164.89 and 392.21 / 369.22
- Axis reversal 1956.03 / 36.33 and 4405.84 / 37.48
- Symmetric cusp 961.08 / 24.90 and 1852.30 / 24.54

Independent adaptive Simpson integration on 3584 synthetic inputs at each tolerance found no violations. Maximum observed errors were 1.445e-5 and 7.387e-10. Near-flat segments trade excess precision for speed. These measurements do not cover all curves or the full renderer.

Background https://doi.org/10.1016/0925-7721(95)00054-2 and https://raphlinus.github.io/curves/2018/12/28/bezier-arclength.html


## Cubic batches and viewport masks

CubicBatch::new computes extrema and bounds. CubicBatch::with_lengths also integrates each curve using the same control differences. Reuse the snapshot until geometry changes. Query visibility_masks for compact blocks or visible_indices to visit candidates in input order. The viewport must include any stroke or effect padding. These are bounding-box tests, not pixel occlusion tests.

Groups of 64 use a group bounding box. If at least half of 16 or more groups span over half the overall width and height, cumulative masks with 32 bins per axis accelerate mixed groups. Equal bins retain exact f64 comparisons. The optional index uses 16.5 MB per million curves.

Run cargo run --release --features serde --example cubic_batch. Median over five executions on one million synthetic cubics. Independent scalar measurements 83.047 ms, combined 68.451 ms. Geometry without integration 45.383 ms ordered and 74.301 ms shuffled. All computed bounds, extrema and lengths matched scalar queries.

Index enumeration timings in ms, direct scan / indexed, excluding preparation.

- 506 candidates ordered 2.0693 / 0.0709, shuffled 2.0803 / 0.2622
- 251502 candidates ordered 2.0673 / 0.4861, shuffled 2.0696 / 1.9804
- All ordered 2.0661 / 1.0029, shuffled 2.0698 / 1.0057

Shuffled quarter-view timings varied and some runs were slower than a direct scan. No renderer benchmark was run.
Background https://diglib.eg.org/items/2c25cee8-21db-4cc1-98a8-91325ddc4cc1 and https://arxiv.org/abs/2605.19200
