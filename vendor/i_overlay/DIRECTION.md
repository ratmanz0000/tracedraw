# Directional candidate search in Frag

The four builds share the Rust 1.97.0 release benchmark example and default
features. The application dependency and public function names are unchanged.

| Build | Library sources |
| --- | --- |
| Original | Published 9.0.1 archive identified in [MATH.md](MATH.md) |
| Adaptive | [Symmetric rounding and adaptive dispatch](ADAPTIVE.md) |
| Local | [Independent x groups and bounded y sweep](LOCAL_GROUPS.md) |
| Direction | Local plus the projected sweep in src/split/solver_fragment.rs |

## Algorithm

The existing x sweep identifies groups separated by strict gaps. For groups
with at least 2,048 edges, sample 16 edges distributed through the group.
A direction needs at least 12 votes. Normalize perpendicular directions to
the same family and quantize the smaller-to-larger component ratio in eighths.
Axis-aligned groups and groups without agreement retain the Local path.
For diagonal ties choose the sign with more sampled edges.

Use the strip coordinate floor((8y - kx) / 2^shift), with signed k from
-8 to 8. Compute in the engine's wider signed integer type. Strip width
is the next power of two at least 16 times the largest sampled major
component. No input points are transformed for intersection arithmetic.
The sample is a cost heuristic. Each actual projected span is checked.

An edge with strip range [lo, hi] is stored once at lo. All prior ranges
have width at most one in strip indices. Any overlapping prior range must
therefore start between lo - 1 and hi, inclusive. The hash table has at
least 64 slots, so querying these at most three slots cannot visit an edge
twice. Collisions can only add candidates. As start x increases, discard
prior edges only when their end x is strictly smaller. Nonvertical edges
touching only at an x boundary cannot produce an interior split. Vertical
contacts still participate. Intersection, rounding, fill and hole ownership
are unchanged.

An edge spanning more than two strips or a bucket exceeding 32 live entries
aborts this group. The caller restores the group's mark checkpoint and
queues it for the normal grid. Previous groups keep their marks. A group
that triggers fallback pays for the unsuccessful search too.

## Evaluation

[Four-build results](audit/direction-comparison.csv) summarize
[2,688 timing rows](audit/direction-runs.csv). Times are milliseconds.
The last three columns are percentage changes in elapsed time against
each reference. Negative means faster. Each of four rounds rotates build
order. Each cell is the median of round medians, with five timed calls
per round through 20k, three at 100k, one at 1M and 5M.

In addition to [the control layouts](LOCAL_GROUPS.md), the audit applies
the invertible mapping (ux - vy, vx + uy) to both sets of rectangles.
It checks every output component and its four corners after the inverse
mapping outside the timed section. The known intersection coordinates
are exactly representable on these inputs.

| Layout | (u, v) | Angle | Frag vs Original | Frag vs Adaptive | Frag vs Local |
| --- | --- | ---: | ---: | ---: | ---: |
| angled | (1, 1) | 45° | -8.3% | -12.9% | -10.7% |
| reverse | (1, -1) | -45° | -6.6% | -9.8% | -7.2% |
| shallow | (2, 1) | 26.6° | -10.9% | -7.3% | -5.5% |
| steep | (1, 2) | 63.4° | -10.1% | -13.6% | -6.7% |
| oblique | (3, -2) | -33.7° | -10.5% | -12.2% | -4.3% |

Each row is the median of eight per-case relative changes (10k, 16k,
20k and 100k input edges, i32 and i64). Across all 40 angled Frag cases
the median changes were -10.0%, -10.4% and -5.9% respectively. The new
build was faster in 37, 37 and 35 of the 40 comparisons. Auto sometimes
routes the same input to List or Tree. Its corresponding median changes
were -19.9%, -4.6% and -4.1%. These measurements are synthetic. Small
differences can reflect machine load. Only Auto was measured above 100k.

### Paired check against Local

The [paired runs](audit/direction-paired.csv) use eight rounds, reversing
the order each time. Each measurement covers three calls through 20k and
one call at 100k or 1M. [Paired changes](audit/direction-paired-summary.csv)
are the median of the eight within-round percentage changes per case.
The wins column counts rounds with a shorter time. The 5M inputs were
measured in the four-build series only.

| Layout | Frag median change | Auto median change |
| --- | ---: | ---: |
| All five slopes | -7.28% | -2.02% |
| Dense | +3.96% | +0.20% |
| Medium | +1.11% | +2.54% |
| Mixed | -6.29% | -2.51% |
| Long | -0.09% | -2.44% |
| Line | +0.12% | -3.14% |

Frag won 32 of 40 sloped cases in this series. At 20k i64, oblique
and steep changed from +11.7% and +12.7% in the four-build run to
-11.30% and -7.16% in paired runs. Steep at 20k i32 instead took
16.17% longer in the paired run. Results on the line control also
vary, even where Auto selects List. Timing differences in control
layouts cannot be assigned to the projection algorithm alone.

The [longer checks](audit/direction-check-summary.csv) repeat selected
cases in six alternating rounds with 13 calls per cell through 20k and
five calls at 100k. See [raw checks](audit/direction-check.csv).
On 45-degree geometry at 20k, forced Frag took 13.56% less time for i32
and 14.01% less for i64 than Local. The 20k steep i32 change reversed to
-5.51%. Remaining increases include dense 100k Frag i32 (+5.01%) and
medium 20k Auto i32 (+11.24%). These repetitions test sensitivity to
run length and do not replace the four-build results.

## Accuracy

All four binaries passed the extended baseline, including diamonds near
both coordinate limits of i16, i32 and i64 checked against List. Unit tests
compare projected marks with exhaustive pairs and check recovery from a late
outlier. The [segment](audit/direction-segments.csv),
[polygon](audit/direction-polygons.csv) and [fixture](audit/direction-fixtures.csv)
tables match Local row for row. The 23 snap deviations and the extreme i32
gap limit described in ADAPTIVE.md remain. No expected coordinates changed
during this revision.

The standalone package test run passed 946 tests with ten ignored.
The timing measurements use optimized builds. The full test run used
the test profile with debug symbols disabled and debug assertions enabled.

## Reproduction

Use the same example registration and audit sources in all four standalone
build directories. The last three arguments of the local mode specify
layout, input edges (multiple of eight) and repetitions.

```sh
cargo +1.97.0 test --locked
cargo +1.97.0 run --release --locked --example math_audit -- local angled 20000 5
cargo +1.97.0 run --release --locked --example math_audit -- local oblique 100000 3
cargo +1.97.0 run --release --locked --example math_audit -- segments
cargo +1.97.0 run --release --locked --example math_audit -- polygons
cargo +1.97.0 run --release --locked --example math_audit -- fixtures
```
