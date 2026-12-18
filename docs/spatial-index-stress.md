# Spatial indexes under repeated moves

See the [Wide Grid rollout plan](wide-grid-rollout.md) for integration
limits and the [four-way benchmark](fast-grid.md) for the final experiments.

This is a standalone library experiment. The [Rust benchmark](../tools/spatial-stress/)
does not change the editor, Kurbo or any existing public function. The benchmark
uses the published Kurbo 0.13.1 to compute cubic bounds. All three indexes
consume the same precomputed rectangles. A query returns unique bounding-box
candidates in input order. It does not perform curve intersections or distance tests.

For the follow-up experiment with two compact layouts and five rotated
runs, see [Compact grids](compact-grid.md). The tables below record the
original three-index experiment.

## Findings

* For small windows in dense clusters, the adaptive grid reduced the 5 million
  curve query from 17.7 to 7.7 microseconds. After the moves it took 9.0
  microseconds versus 19.5 for Grid. Keeping both parent and child lists cost
  90.65 MiB versus 42.88 MiB. Grid updated 64 items in 58.8 microseconds
  versus 100.9 for Adaptive.
* With long crossing curves at 5 million, coarse cells reduced index storage
  from 154.46 to 53.79 MiB and the median update from 145.0 to 58.7
  microseconds. A small query initially took 17.7 microseconds versus 7.7 for
  Grid. The coarser buckets contain more candidates to check.
* The packed R-tree had the fastest initial dense queries at all three sizes.
  The implementation refits ancestors without moving entries between leaves.
  On 1 million dense curves, a 4 by 4 query rose from 28.4 to 137.7
  microseconds after the moves. A dynamic tree with reinsertion or periodic
  repacking would need a separate comparison.
* Keep Grid as a baseline for editing dense scenes. Consider a separate
  coarse level for long curves when memory or updates dominate. No single
  index led on every metric. These measurements do not establish an automatic
  switching threshold for real documents.

## Measurements

Windows x64, Rust 1.97.0, release, one codegen unit, a single pinned logical
processor. Values below are medians of three runs with rotated algorithm
order. Build is in milliseconds. Query and update times are in microseconds.
The small window is 0.5 by 0.5 and the regular window is 4 by 4. Both use the
same 64 centers before and after 1,000 batches of 64 translations.
Memory is the sum of retained vector capacities and boxed subgrids in MiB.
It excludes the common rectangle array (32 bytes per curve), the results
buffer, stack, allocator overhead and transient build allocations.

### Dense clusters

| Curves | Index | Build ms | Small before / after | Regular before / after | 64 moves | MiB before / after |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 100000 | Grid | 6.5 | 2.9 / 2.6 | 29.7 / 19.6 | 14.8 | 0.86 / 1.15 |
| 100000 | Adaptive | 9.2 | 3 / 1.4 | 37.1 / 20.2 | 22.8 | 1.83 / 2.13 |
| 100000 | RTree | 32.1 | 2 / 198.9 | 27 / 193.4 | 14.8 | 1.53 / 1.53 |
| 1000000 | Grid | 47.9 | 11 / 10.7 | 48 / 47.8 | 24.4 | 8.27 / 8.61 |
| 1000000 | Adaptive | 223.5 | 4.2 / 5.2 | 59.5 / 49.7 | 62.4 | 18.17 / 18.53 |
| 1000000 | RTree | 740.1 | 2.6 / 136.2 | 28.4 / 137.7 | 50.6 | 11.90 / 11.90 |
| 5000000 | Grid | 392.8 | 17.7 / 19.5 | 72.8 / 72.3 | 58.8 | 42.88 / 43.25 |
| 5000000 | Adaptive | 1333.0 | 7.7 / 9 | 68.2 / 85.4 | 100.9 | 90.65 / 91.06 |
| 5000000 | RTree | 10539.3 | 5.1 / 40.5 | 43.6 / 73.8 | 83.8 | 62.41 / 62.41 |

### Long crossing curves

| Curves | Index | Build ms | Small before / after | Regular before / after | 64 moves | MiB before / after |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 100000 | Grid | 14.0 | 3.3 / 4.8 | 8.6 / 10.8 | 42.5 | 3.06 / 3.10 |
| 100000 | Adaptive | 6.8 | 5.2 / 6.2 | 9.1 / 9.9 | 14.2 | 1.04 / 1.16 |
| 100000 | RTree | 45.2 | 28.1 / 155.9 | 31.2 / 204.7 | 14.3 | 1.53 / 1.53 |
| 1000000 | Grid | 211.0 | 7.2 / 8.1 | 18.8 / 15.9 | 102.2 | 31.96 / 32.01 |
| 1000000 | Adaptive | 107.8 | 10.7 / 12.2 | 17.2 / 20.6 | 30.1 | 10.57 / 10.96 |
| 1000000 | RTree | 1159.6 | 88 / 311.2 | 101.1 / 301.5 | 46.5 | 11.90 / 11.90 |
| 5000000 | Grid | 1000.7 | 7.7 / 13.2 | 19.4 / 26.4 | 145 | 154.46 / 154.51 |
| 5000000 | Adaptive | 1258.3 | 17.7 / 18.5 | 23.2 / 22.1 | 58.7 | 53.79 / 54.30 |
| 5000000 | RTree | 9827.9 | 123.5 / 235.2 | 131.2 / 187 | 56.7 | 62.41 / 62.41 |

## Workloads and limits

The square widths are 320, 1024 and 2240. The dense workload puts 90% of
curve centers in 8 by 8 patches at the center of each 64 by 64 block. The
remaining centers are uniform. Queries target those patches. In the crossing
workload 10% of the curves span 128 by 16 or 16 by 128 units with alternating
orientation. The others span 1 by 0.5. Centers and query windows are uniform.

Grid uses cells of width 8. Adaptive subdivides a cell into 16 cells of
width 2 above 256 references and merges below 96. Rectangles wider or taller
than 32 go to a separate width-32 grid. Both grids remove entries by linear
search and swap removal. The packed R-tree uses spatial slices and tiles
with up to 16 children or entries per node. No rebuild occurs during edits.

Each update samples 64 ids with replacement and translates each bounding
rectangle by up to 64 units per axis with wraparound of its center.
No new bounds need to be computed for translations. The 64,000 writes touch
a larger fraction of the smaller scenes. The workload can disperse clusters.
Changes in query time can reflect both index quality and changing hit counts.
The raw CSV files include hit counts, p95 times for regular queries and
updates, and each build time. These are wall times on a shared machine.
Small differences and individual spikes should be treated cautiously.

A warm-up precedes three measured query passes. Sorting and deduplication
are timed. Scene generation, verification and memory accounting are outside
the timers. Each run checks selected windows against a linear scan before,
during and after edits. Unit tests cover all sampled windows on smaller scenes,
boundary contact, changing object sizes and repeated split and merge cycles.

[Reproduction steps](../tools/spatial-stress/README.md) ·
[Run 1](../tools/spatial-stress/results/first.csv) ·
[Run 2](../tools/spatial-stress/results/second.csv) ·
[Run 3](../tools/spatial-stress/results/third.csv)
