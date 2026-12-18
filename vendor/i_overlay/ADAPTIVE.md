# Local i_overlay 9.0.1 comparison

This records the first adaptive revision. The subsequent [local Frag comparison](LOCAL_GROUPS.md)
includes this revision as the middle reference.

This experiment is isolated from the application. The package keeps the original
function names and default features. [Baseline](MATH.md) identifies the crate
archive and prior measurements.

## Intersection changes

The private kernel uses an axis as the origin when available. A horizontal and
a vertical edge intersect at the two fixed coordinates. For a single axis,
round the positive displacement along the ordered axis to the nearest grid
step, with exact halves rounded up. For two oblique edges, choose the lesser
start point in lexicographic order as the common origin before using the
existing wide product arithmetic. If two snap candidates tie, use the same
ordering of edge starts. Edge ownership still follows the input order.

The symmetry guarantee concerns swapping two normalized input edges.
It does not imply invariance under rotating the grid or changing its scale.
The boundary oracle for i16, i32 and i64 now checks nearest rounding and both
input orders. Its previous horizontal exception explicitly required truncation.

| Per engine | Original | Adaptive |
| --- | ---: | ---: |
| Pair classifications or collinear masks differing from the oracle | 0 | 0 |
| Point changes after swapping arguments | 99,666 | 0 |
| Horizontal errors above half a step | 49,752 | 17 |
| Vertical errors above half a step | 49,622 | 6 |
| Shallow-angle point changes after swapping arguments | 3 | 0 |

These are kernel counts from 2,400,000 pairs per engine. Rechecking the 23
remaining deviations with zero snap radius removed all 23. Default snapping
is retained. The 300,000 polygon inputs across eight configurations gave
identical aggregate accuracy CSVs. The i32 gap losses remain at 12,942 and
19,034 for spans of 10 and 100 km respectively, per strategy. Scaling happens
before intersection. The i64 runs preserved all the tested gaps.

### Coarse integer outputs

Six upstream checks initially disagreed with the new coordinates. The exact
fixtures for two inputs changed. No tests were removed. In test_129 the Clip
and InverseDifference contours lose (-2, 0), while Union and Xor gain (1, -1).
In issue 91 the hole now touches its owner at (-3, 4). OGC returns a separate
ring. Ordinary and vector output encode a loop within the owner's contour.
The revised check requires exactly one such loop with opposite winding and
checks both rings after splitting at the contact. Code that counts separate
contours may observe a different count.

The fixtures audit compares Boolean combinations of independently computed
input windings to output winding at 1,080,000 sample points per operation.
On the unit grid, mismatches fell from 33,610 to 26,826 for the owner case
and from 36,298 to 34,190 for test_129 Union. At 10,000 times the resolution
both versions produced the same counts, zero for the owner and 21 for Union.
Sampling measures fill disagreement and cannot establish topological equivalence.
See [original](audit/original-fixtures.csv) and [local](audit/adaptive-fixtures.csv).

## Auto dispatch

After sorting and merging, a list scan stops once the next start x exceeds
the current end x. Compare each end with the start 128 positions ahead.
A strict gap for every comparison bounds the scan to 127 successors per edge.
This linear check uses constant extra space and can exit at the first violation.

1. Split with List below 4,000 segments or when the window bound holds.
2. Otherwise choose Frag above 16,000 segments, or when more than 1/16 of
   the edges reach at least 256 positions ahead. Use Tree for the remainder.
3. Recheck the window for filling after splitting. Use the original 8,000
   threshold for small fills. Larger bounded fills can use List too.

Forced modes keep the original behavior, including the fragmentation
fallback for Tree above 16,000 merged segments. The cutoffs are empirical.
A single very long outlier can disqualify an otherwise narrow list window.

## Performance

[Comparison CSV](audit/comparison.csv) gives all 202 comparisons in ms.
Negative change means less time. The full run has 23 layouts and sizes times
eight modes. Check the [original](audit/original-timing.csv) and
[adaptive](audit/adaptive-timing.csv) runs for min, median and max.
[Paired measurements](audit/paired.csv) repeat short Auto tests, kernel
families and polygon families in four rounds, alternating version order.
The comparison uses the median of the four seven-run medians for those
cases. The larger Auto cases and forced modes use the full runs. The latter
were sequential, so small differences and machine load can affect rankings.
These are synthetic inputs, not application frame times.

| Auto input | Original i32 | Local i32 | Original i64 | Local i64 |
| --- | ---: | ---: | ---: | ---: |
| Angled, 16k | 13.37 | 7.18 | 22.10 | 11.72 |
| Long, 16k | 49.02 | 31.35 | 75.88 | 45.82 |
| Medium, 100k | 33.85 | 32.96 | 48.83 | 46.97 |
| Line, 1M | 735.94 | 297.15 | 832.43 | 400.96 |
| Line, 5M | 5627.87 | 1382.10 | 6410.80 | 1958.76 |
| Dense, 20k | 7.20 | 7.96 | 11.04 | 10.74 |
| Dense, 1M | 392.93 | 379.71 | 551.30 | 558.80 |
| Dense, 5M | 2382.21 | 2081.51 | 4044.30 | 3155.44 |

The dense 20k i32 case regressed 10.6% and the vertical i32 kernel regressed
7.9%. Large dense sets still use the same split strategy in both versions.
Their timing differences cannot be attributed solely to dispatch.
All timed layout runs validated the exact output vertices outside the timer.

## Reproduction

Use Rust 1.97.0 with the packaged lockfile. Run the example in this directory.
For the reference build, unpack the original archive in an isolated directory
and use the same audit sources and example registration with the original src.
Use separate target directories for the two builds.

```sh
cargo +1.97.0 run --release --locked --example math_audit -- segments
cargo +1.97.0 run --release --locked --example math_audit -- polygons
cargo +1.97.0 run --release --locked --example math_audit -- fixtures
cargo +1.97.0 run --release --locked --example math_audit -- timing
cargo +1.97.0 run --release --locked --example math_audit -- short
cargo +1.97.0 run --release --locked --example math_audit -- kernel-speed
cargo +1.97.0 run --release --locked --example math_audit -- polygon-speed
```

The timing layouts follow [the original setup](MATH.md) plus a 16-row medium
layout up to 100k. Kernel timings include integer point construction and
classification. Polygon timings include output destruction. Both exclude input
generation. See [original pairs](audit/original-segments.csv),
[local pairs](audit/adaptive-segments.csv), [original polygons](audit/original-polygons.csv)
and [local polygons](audit/adaptive-polygons.csv).

## Follow-up experiments

* Profile fragment buffer allocation and sorting around 16k to 20k edges.
  Compare different fragment counts on the same span and crossing distribution.
* Partition independent runs at strict x gaps using a running maximum end x.
  Verify hole ownership and provenance before joining separately processed runs.
* Benchmark native u128 intermediate products for i32 oblique crossings against
  the current composite product. Keep i64 wide arithmetic and verify exact ties.
* Evaluate adapter resolution against requested tolerances before choosing i64.
  Keep this separate from the integer rounding tests.
