# Local grid selection

The standalone benchmark adds Local alongside the unchanged Auto policy.
Local stores a single lower-corner anchor for boxes up to 8 by 8. Each
parent tracks its own maximum width and height. Expanded queries round
outward and use an exact inclusive box test. Stale maxima after an edit
may increase scanning but cannot drop candidates. Larger boxes use a
separate overlap grid with step 32. This differs from Auto's cutoff of 32.
Results measure all these changes together.

A box scores 0, 1 or 3 for longest sides up to 2, 4 or 8. An 8 by 8 parent
remains flat until it has more than 256 anchors and its mean is below 2.5.
A subdivided parent returns to flat below 96 anchors or at a mean of 2.75
or more. Other parents use [Auto's step rule](auto-grid.md). Only affected
parents are reconsidered. Local counts all transitions including splits and
merges in the resizes field. Auto counts step changes only. In the largest
mixed scene Local chose 1632 step-1 parents and 1636 step-2 parents.
No Local transitions occurred in that scene during random moves.
A dedicated test forces flat, subdivided and flat states repeatedly.

## Reproduction

Use the standalone workspace at tools/spatial-stress with Rust 1.97.0.
Run `cargo test --workspace --locked` and `cargo build --release --locked`.
Pass `first --local`, `second --local` and `third --local` to the executable.
An optional third argument selects one index, for example `first --local BVH`.
For the separate immutable reference use
`cargo run --release --locked --manifest-path batch/Cargo.toml` with the
repository's vendor/kurbo at the relative path in that manifest.

See [raw CSV files](../tools/spatial-stress/results/local/).
Seven implementations ran in three orders before the binary tree mode
was added. BVH ran separately once using the same scenes, median splits
on the longest axis and 16 entries per leaf. The current full command
also includes BVH. RTree uses up to 16 children. CubicBatch ran once
separately using the local Kurbo fork. Its construction includes computing
bounds and extrema. It has no incremental edit operation. Its CSV measures
initial queries only. All other indexes use the same precomputed Kurbo
0.13.1 bounds. They include sorting and deduplication in query time.
Reported MiB count retained heap capacities for the index only.

Each scene uses 64 windows of each size, one warm-up and three timed
passes. Edits comprise 1000 batches of 64. Selected results are checked
against a linear scan. Times below are component-wise medians across runs.
Machine load varied substantially. In the largest mixed scene Local's
4 by 4 medians ranged from 58.6 to 108.9 us. Local beat Grid in two
of three runs. The small-window advantage before edits was narrow.
After edits Grid won that comparison. On crossing scenes Local still
spends more time than Grid searching the coarse grid. The experiment
does not establish a universal winner or application-level speedups.

## Mixed geometry

| Curves | Index | Build ms | 4x4 us | p95 us | Small us | Edit 64 us | After us | Small after us | MiB |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 100000 | Grid | 5.499 | 47.1 | 214.8 | 8.2 | 24.4 | 25 | 5.3 | 1.154 |
| 100000 | Adaptive | 16.784 | 135.3 | 486.7 | 6.7 | 69.7 | 60.2 | 6.7 | 4.23 |
| 100000 | Hybrid | 16.826 | 143.8 | 582.3 | 25.3 | 57.6 | 77.5 | 16.2 | 3.049 |
| 100000 | Fine | 30.564 | 321.7 | 1505.6 | 48.7 | 176.6 | 162.4 | 23.2 | 7.749 |
| 100000 | Auto | 18.903 | 157.3 | 348.7 | 30.5 | 48.6 | 79.9 | 13.7 | 1.963 |
| 100000 | Local | 13.062 | 42 | 118.5 | 12 | 13.7 | 31 | 11.9 | 0.685 |
| 100000 | RTree | 37.925 | 46.6 | 95.6 | 9.8 | 14.9 | 298.3 | 151.5 | 1.53 |
| 100000 | BVH | 47.181 | 67.5 | 175.3 | 17.3 | 27.3 | 474.1 | 370.5 | 1.763 |
| 100000 | CubicBatch | n/a | 97.7 | 157.9 | 88 | n/a | n/a | n/a | n/a |
| 1000000 | Grid | 78.944 | 102.8 | 366.1 | 28 | 86.5 | 98.5 | 29.9 | 11.68 |
| 1000000 | Adaptive | 334.059 | 189.8 | 675.7 | 19 | 317.2 | 180.1 | 22.3 | 43.038 |
| 1000000 | Hybrid | 262.569 | 204.7 | 803 | 43.1 | 215.3 | 192.4 | 42.9 | 30.971 |
| 1000000 | Fine | 426.99 | 384.2 | 1759.5 | 63.3 | 482.5 | 375.8 | 61 | 78.987 |
| 1000000 | Auto | 227.706 | 196.8 | 567.3 | 47.9 | 135 | 184.1 | 44.7 | 19.542 |
| 1000000 | Local | 155.117 | 68.4 | 156.8 | 24.9 | 37.7 | 75.8 | 33.5 | 6.98 |
| 1000000 | RTree | 1131.023 | 62.4 | 138.3 | 15.9 | 55.6 | 212.2 | 158 | 11.896 |
| 1000000 | BVH | 1410.838 | 70.8 | 157.7 | 21.6 | 70.5 | 272 | 211.1 | 15.629 |
| 1000000 | CubicBatch | n/a | 586.2 | 1030.4 | 510.9 | n/a | n/a | n/a | n/a |
| 5000000 | Grid | 392.209 | 94.9 | 300.7 | 25.2 | 78.6 | 86.4 | 28.2 | 57.273 |
| 5000000 | Adaptive | 1559.462 | 200.7 | 607.3 | 26.8 | 346.7 | 261.3 | 32.9 | 213.846 |
| 5000000 | Hybrid | 1862.609 | 385.2 | 3092.3 | 56.4 | 277.7 | 322.5 | 85.3 | 155.072 |
| 5000000 | Fine | 1946.63 | 581.4 | 1937.5 | 71.5 | 468 | 652.9 | 85.9 | 394.761 |
| 5000000 | Auto | 928.411 | 181.2 | 359.2 | 52.7 | 156.8 | 241.2 | 59.5 | 100.056 |
| 5000000 | Local | 638.487 | 67.4 | 113.2 | 24.1 | 34.5 | 72.2 | 34.9 | 34.244 |
| 5000000 | RTree | 6506.077 | 59.1 | 108.1 | 21.8 | 59.9 | 97.2 | 53.5 | 62.414 |
| 5000000 | BVH | 9172.057 | 106.6 | 191.2 | 33.4 | 123.9 | 173.9 | 105.4 | 102.147 |
| 5000000 | CubicBatch | n/a | 1988.5 | 3715.5 | 1941.9 | n/a | n/a | n/a | n/a |
