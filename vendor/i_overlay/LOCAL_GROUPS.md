# Local groups in Frag

For the follow-up experiment see [directional search](DIRECTION.md).

This is the second local experiment on i_overlay 9.0.1. The public API and
the application dependency remain unchanged. The reference is the published
crate identified in [the baseline](MATH.md). The previous build contains
[adaptive dispatch and symmetric rounding](ADAPTIVE.md). Only two library
source files differ from that build, split/solver_fragment.rs and
split/grid_layout.rs. To reconstruct the previous library in a separate
benchmark directory, start from the published src and use the current
core/solver.rs and split/cross_solver.rs there.

## Why local processing is safe

After sorting and merging, scan edges by their starting x coordinate.
Track the maximum end x since the last gap. A strict gap rules out any
intersection across it. A shared x stays in the same group, including vertical
edges and endpoints. The split is purely a candidate search optimization.
Groups keep the original segment indices, mark sorting, edge metadata store,
winding rules and hole binding. Rounded intersections trigger another pass
with newly determined groups.

* Below 256 total edges, explicit Frag keeps the existing grid.
* Groups of up to 32 edges use the sorted x scan directly.
* Groups up to 32,768 edges can use a reusable array of y intervals and
  indices. Sweep by lower y, reject disjoint x ranges and call the original
  intersection kernel in segment order. The scan stops only at a strict y gap.
* A window of 64 positions (16 from 4,096 edges) bounds the inner sweep.
  If an interval reaches that far, defer the entire group before emitting any
  local marks. For large groups a horizontal probe can reject the candidate
  earlier. Groups over the size limit also go to the regular grid.
* The grid now reserves through the final occupied column inclusively.
  The old count skipped the final column of every nonvertical segment,
  including the only occupied column for short edges.

These cutoffs are tuning choices. A bridge spanning multiple regions will
keep them together. Large connected drawings may see extra scanning cost.
The default single-threaded build was measured.

## Protocol

[Results](audit/local-comparison.csv) contain 104 comparisons.
[Raw runs](audit/local-runs.csv) use original, adaptive and local for the three
builds. Negative percentages mean lower elapsed time. Rust 1.97.0 release on
Windows x64, same example and package lockfile, three separate target directories.
Each round rotates version order. Through 20k input edges the table reports
the median of five rounds of five repetitions. At 100k it uses three rounds
of five. At 1M and 5M it uses three single measurements per build and engine.
Run-to-run variation limits small percentage comparisons.

Inputs use [the previous layouts](ADAPTIVE.md). Mixed alternates 128 isolated
pairs with one column of 128 vertically stacked pairs. The timer includes
construction, conversion, splitting, filling and shape extraction. Generation,
vertex verification and dropping output shapes are outside the timer.
Every timed operation checks the exact four corners of each output component
and enforces a one-to-one mapping to the expected pair. Long stops at 20k,
angled and medium at 100k. Dense, mixed and line reach 5M. Both Frag and Auto
are timed through 100k, then Auto only. Large dense and mixed inputs select
Frag in both local builds. The line layout is a control for the List path.

The [exploratory repeats](audit/local-repeat.csv) used a 64-position window
at every size. They exposed an angled regression and are excluded from the
final table.

## Measurements

| Auto layout | Engine | Original ms | Previous ms | Local ms |
| --- | --- | ---: | ---: | ---: |
| Dense 20k | i32 | 10.97 | 10.35 | 9.47 |
| Dense 20k | i64 | 16.28 | 17.88 | 12.86 |
| Dense 1M | i32 | 540.47 | 519.81 | 466.14 |
| Dense 1M | i64 | 773.30 | 758.17 | 662.54 |
| Dense 5M | i32 | 2265.92 | 2196.88 | 1956.85 |
| Dense 5M | i64 | 3029.90 | 3065.48 | 2673.39 |
| Mixed 5M | i32 | 2945.86 | 2890.22 | 1721.49 |
| Mixed 5M | i64 | 3901.16 | 3733.46 | 2462.86 |
| Long 20k | i32 | 105.99 | 109.34 | 11.85 |
| Long 20k | i64 | 161.99 | 165.83 | 17.11 |

Local was faster than the previous build in 83 of 104 rows. All 20 dense
rows improved against both references. The largest benefits are on long
strips with little y overlap. These strips would otherwise be copied across
many columns. They do not model all-to-all crossings.

Forced Frag improved against the previous build in 42 of 46 rows.
The four slower rows were angled, with a maximum increase of 9.6% at
20k i32. Auto also showed variation on paths unaffected by this change,
including the line control at 10k i64 (+16.5%). No speedup is guaranteed for
individual files.

## Correctness

The [pair](audit/local-segments.csv), [polygon](audit/local-polygons.csv)
and [fixture](audit/local-fixtures.csv) measurements matched the previous
build row for row. The original measurements were verified against their
archived CSVs. Small inputs alone do not exercise the new dispatch. The
library tests also check strict-gap contacts, rounded intersections, grid
fallback in a mixed batch, final-column capacity, and a crowded pocket
away from the probe. The integration tests check 2,580 holes against their
expected rings and compare 1,568 pairs of triangles against List across
four Boolean operations and two fill rules.

The initial i32 loss of tiny gaps at extreme spans is unchanged. No changes
were made to the coordinate adapter, rounding or the grid of input values.

## Running the audit

Run the following commands from the local library directory. The local
benchmark arguments are layout, number of input edges (multiple of eight)
and number of repetitions. Use the same audit sources in all three builds.

```sh
cargo +1.97.0 run --release --locked --example math_audit -- local dense 20000 5
cargo +1.97.0 run --release --locked --example math_audit -- local mixed 1000000 1
cargo +1.97.0 run --release --locked --example math_audit -- segments
cargo +1.97.0 run --release --locked --example math_audit -- polygons
cargo +1.97.0 run --release --locked --example math_audit -- fixtures
cargo +1.97.0 test --locked
```
