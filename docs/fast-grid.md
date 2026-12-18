# Fast and Wide local grids

These variants of [Local](local-grid.md) share its membership, thresholds,
conservative search expansion and exact inclusive box semantics.
They live only in the spatial-stress workspace.

## Storage and search

Fast caches the anchor's unit slot in the upper byte of a 32-bit entry.
Redistribution uses this slot instead of loading the source box. Flat
cells reject impossible slots using a 64-bit window mask. A box with
a side longer than 8 uses a 32-unit coarse grid instead. Fast stores
four occupancy bits per axis in its upper byte. Both axes must overlap
before the exact box test. With more than 2^24 objects, short IDs and
Fast coarse IDs revert to Local storage.

Wide uses the same short path. Its coarse entries use two 32-bit words,
one full ID and one local bounds code. Four lanes encode the lower edges
and reversed upper edges with 7-bit precision at a quarter-unit step.
A query encodes opposite edges. Guard bits keep subtraction independent
between lanes. A negative comparison rejects the entry. Four strict
positive comparisons prove overlap by monotonicity. Equality on any
lane, including clamped endpoints, requires the original f64 box test.
Results are sorted and deduplicated. Coarse edits move whole pairs.
Reference counts count IDs, while size includes both words.

## Reproduction

Use Rust 1.97.0 and the standalone tools/spatial-stress workspace.
Run `cargo test --workspace --locked --release` and
`cargo build --locked --release`. Invoke the release binary with each
of first, second, third and fourth as the first argument. Add --wide for
crossing scenes and --wide --short for dense and mixed scenes.
The independent Fast pilot uses first, second and third with --fast,
then the same with --fast --reverse. The pilot preceded the Wide variant
and is excluded from the four-way medians.

The two four-way suites rotate order across four runs. The reported
numbers are component-wise medians, averaging the middle pair.
Each query set has 64 windows, one warmup and three timed passes.
Queries include sorting and deduplication. Small windows are 0.5 by 0.5,
regular windows 4 by 4. Each case moves 64 objects per batch for 1000
batches. Sampled queries are checked against exhaustive scans. Memory is
retained index capacity, excluding source bounds, allocator overhead and
query scratch. Construction starts after Kurbo computes the boxes.
This measures bounding-box search on synthetic workloads. Machine load
and cache state affect short timings.

Raw results are available for [crossing](../tools/spatial-stress/results/wide/),
[dense and mixed](../tools/spatial-stress/results/short/) and the
[Fast pilot](../tools/spatial-stress/results/fast/).

## Median measurements

| Objects | Scene | Index | Build ms | Regular us | Regular p95 us | Small us | Edit 64 us | Regular after us | Small after us | MiB |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 100000 | crossing | Grid | 6.92 | 8.55 | 21.95 | 2.55 | 28.75 | 8.05 | 4.20 | 3.06 |
| 100000 | crossing | Local | 3.81 | 7.00 | 14.70 | 4.20 | 9.05 | 6.95 | 4.95 | 0.89 |
| 100000 | crossing | Fast | 4.35 | 7.60 | 17.60 | 5.80 | 9.55 | 7.55 | 6.35 | 0.89 |
| 100000 | crossing | Wide | 4.49 | 5.50 | 11.95 | 3.00 | 10.05 | 5.60 | 3.70 | 1.25 |
| 1000000 | crossing | Grid | 95.28 | 15.00 | 31.35 | 5.10 | 83.80 | 14.55 | 6.40 | 31.96 |
| 1000000 | crossing | Local | 44.93 | 14.40 | 25.95 | 10.00 | 19.40 | 14.50 | 11.55 | 9.20 |
| 1000000 | crossing | Fast | 50.55 | 11.20 | 21.75 | 8.80 | 22.35 | 11.75 | 10.95 | 9.20 |
| 1000000 | crossing | Wide | 50.27 | 5.80 | 11.35 | 3.80 | 27.85 | 6.30 | 4.00 | 13.09 |
| 5000000 | crossing | Grid | 695.98 | 18.35 | 38.85 | 6.85 | 111.20 | 18.50 | 8.90 | 154.46 |
| 5000000 | crossing | Local | 416.28 | 19.25 | 34.00 | 14.15 | 33.40 | 18.90 | 14.45 | 45.88 |
| 5000000 | crossing | Fast | 460.19 | 14.05 | 27.05 | 10.90 | 34.65 | 14.15 | 11.35 | 45.88 |
| 5000000 | crossing | Wide | 453.43 | 8.00 | 16.20 | 5.50 | 42.75 | 6.80 | 3.90 | 64.97 |
| 100000 | dense | Grid | 3.35 | 27.15 | 51.45 | 3.50 | 10.30 | 14.30 | 1.75 | 0.86 |
| 100000 | dense | Local | 10.01 | 18.55 | 35.65 | 2.40 | 6.35 | 8.75 | 1.15 | 0.74 |
| 100000 | dense | Fast | 5.47 | 16.25 | 26.50 | 2.30 | 6.50 | 8.60 | 1.15 | 0.74 |
| 100000 | dense | Wide | 5.31 | 16.70 | 27.50 | 2.35 | 6.45 | 8.70 | 1.10 | 0.74 |
| 100000 | mixed | Grid | 3.59 | 36.70 | 182.15 | 7.20 | 20.15 | 20.00 | 4.70 | 1.15 |
| 100000 | mixed | Local | 6.88 | 24.65 | 53.95 | 7.90 | 8.50 | 15.85 | 6.40 | 0.69 |
| 100000 | mixed | Fast | 4.18 | 32.85 | 84.75 | 8.20 | 9.05 | 15.95 | 6.00 | 0.69 |
| 100000 | mixed | Wide | 4.25 | 25.40 | 50.35 | 8.35 | 10.20 | 17.65 | 5.90 | 0.69 |
| 1000000 | dense | Grid | 33.53 | 41.15 | 80.30 | 10.45 | 19.95 | 38.45 | 9.60 | 8.27 |
| 1000000 | dense | Local | 140.75 | 24.25 | 40.95 | 3.30 | 16.70 | 26.65 | 3.45 | 7.52 |
| 1000000 | dense | Fast | 47.31 | 27.45 | 51.40 | 3.35 | 16.40 | 24.20 | 3.10 | 7.52 |
| 1000000 | dense | Wide | 47.40 | 26.05 | 44.80 | 3.35 | 18.10 | 25.15 | 3.25 | 7.52 |
| 1000000 | mixed | Grid | 39.41 | 67.85 | 234.45 | 17.75 | 44.40 | 63.45 | 19.20 | 11.68 |
| 1000000 | mixed | Local | 92.14 | 44.95 | 95.20 | 17.30 | 17.85 | 49.45 | 22.00 | 6.98 |
| 1000000 | mixed | Fast | 39.94 | 45.10 | 100.05 | 15.70 | 18.20 | 48.80 | 20.10 | 6.98 |
| 1000000 | mixed | Wide | 40.26 | 46.50 | 105.85 | 16.20 | 18.50 | 49.45 | 20.30 | 6.98 |
| 5000000 | dense | Grid | 202.12 | 51.45 | 99.30 | 13.70 | 37.45 | 50.35 | 13.35 | 42.88 |
| 5000000 | dense | Local | 779.79 | 31.25 | 52.75 | 4.85 | 30.25 | 31.60 | 5.10 | 37.34 |
| 5000000 | dense | Fast | 274.34 | 32.65 | 56.45 | 4.90 | 30.95 | 30.85 | 4.95 | 37.34 |
| 5000000 | dense | Wide | 267.93 | 30.45 | 51.85 | 4.85 | 30.25 | 30.35 | 4.80 | 37.34 |
| 5000000 | mixed | Grid | 227.30 | 84.35 | 257.65 | 24.85 | 67.95 | 81.65 | 26.25 | 57.27 |
| 5000000 | mixed | Local | 551.07 | 68.55 | 108.75 | 24.55 | 34.10 | 69.00 | 28.65 | 34.24 |
| 5000000 | mixed | Fast | 248.30 | 65.85 | 107.00 | 24.20 | 34.85 | 66.75 | 28.15 | 34.24 |
| 5000000 | mixed | Wide | 247.36 | 65.50 | 104.80 | 24.65 | 34.60 | 65.05 | 27.85 | 34.24 |

At five million crossing curves Wide cut small-window time from 14.15
to 5.50 us versus Local. It also used 19.10 MiB more and took longer
to build and edit. At 100k Grid still won small crossing queries.
In dense and mixed scenes Fast and Wide perform the same short-object
work. The build improvement over Local is substantial, while Grid still
builds faster. Mixed small queries after moves still favor Grid.
