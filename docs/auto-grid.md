# Local child resolution in the spatial stress harness

Run `cargo run --release --locked -- first --auto` from tools/spatial-stress.
Repeat with second and third, then add --reverse for the other three orders.
The default suite remains separate. The last seven CSV fields count parents
with child steps 1, 2 and 4 before and after movement, then changes of step
inside existing subdivisions. Splits and merges are excluded from that counter.

## Decision rule

Each 8 by 8 parent splits above 256 members and merges below 96.
Hybrid uses step 2. Fine uses step 1. Auto shares Fine's bulk loader,
then chooses a step separately for each split parent. Hybrid loads incrementally,
so build times also reflect the loading strategy.

Score each member by the longer side of its Kurbo bounding box.
Sides up to 2 score 0, up to 4 score 1, and larger sides score 3.
Sides above 32 go to the separate coarse grid. Short boxes have a single
anchor. Wider boxes may occupy many children. A high average score favors
fewer copies. The thresholds are experimental.

| Previous step | Choose 4 if mean at least | Otherwise choose 1 if count at least | And mean at most |
|---|---:|---:|---:|
| Initial | 1.5 | 512 | 0.25 |
| 1 | 1.75 | 384 | 0.375 |
| 2 | 1.75 | 640 | 0.125 |
| 4 | 1 | 640 | 0.125 |

All other cases use step 2. Integer comparisons avoid division. Edits
update local counts and scores, including parents losing members. Separate
entry and exit thresholds reduce repeated rebuilding near a boundary.
Rebuilding collects unique IDs before redistribution.

## Measurement

The six release runs cover all orders on one logical CPU. Each value below
is the median of the six corresponding run statistics. Times can vary with
machine load. Memory counts retained index allocations, excluding source
boxes, query scratch space, allocator overhead and temporary build buffers.
Build starts after computing the boxes. Each query suite warms up once
and times three passes over 64 windows. Searches include sorting and
deduplication. Each run includes 1,000 batches of 64 movements per case.
Selected windows are checked against a linear scan before, midway through
and after movement. These are bounding-box hits, not curve intersections.

Dense uses clusters of short curves. Crossing mixes uniformly distributed
short curves with 10% long horizontal or vertical curves. Mixed uses
clustered regions with boxes of 1 by 0.5, 3 by 1.5 and 6 by 4.
See [raw measurements](../tools/spatial-stress/results/auto/).

| Curves | Scene | Index | Build ms | 4x4 us | p95 us | 0.5x0.5 us | Edit 64 us | Edit p95 us | 4x4 after us | MiB | MiB after |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 100000 | dense | Hybrid | 12.57 | 30.00 | 61.05 | 5.25 | 9.50 | 16.95 | 16.30 | 0.58 | 0.83 |
| 100000 | dense | Fine | 11.63 | 28.35 | 51.95 | 2.70 | 7.60 | 14.60 | 13.00 | 0.71 | 0.98 |
| 100000 | dense | Auto | 9.69 | 26.95 | 51.15 | 2.85 | 9.45 | 17.00 | 12.15 | 0.71 | 0.97 |
| 100000 | crossing | Hybrid | 8.15 | 7.90 | 16.40 | 4.75 | 10.55 | 18.00 | 8.85 | 0.86 | 0.96 |
| 100000 | crossing | Fine | 4.11 | 9.05 | 19.20 | 5.55 | 11.30 | 17.60 | 9.15 | 0.86 | 0.96 |
| 100000 | crossing | Auto | 6.50 | 9.25 | 19.05 | 5.15 | 13.45 | 22.85 | 8.65 | 0.86 | 0.96 |
| 100000 | mixed | Hybrid | 16.51 | 136.10 | 505.75 | 19.20 | 50.20 | 101.05 | 63.25 | 3.05 | 3.44 |
| 100000 | mixed | Fine | 27.40 | 320.50 | 1873.45 | 42.05 | 143.85 | 357.50 | 145.55 | 7.75 | 8.22 |
| 100000 | mixed | Auto | 19.81 | 127.10 | 272.35 | 22.25 | 33.85 | 57.00 | 62.35 | 1.96 | 2.38 |
| 1000000 | dense | Hybrid | 125.63 | 35.70 | 64.05 | 7.75 | 25.30 | 40.60 | 40.10 | 5.92 | 6.23 |
| 1000000 | dense | Fine | 243.26 | 33.10 | 66.20 | 3.70 | 19.80 | 34.10 | 29.75 | 7.16 | 7.49 |
| 1000000 | dense | Auto | 100.38 | 32.70 | 54.25 | 3.70 | 21.55 | 37.35 | 34.90 | 7.16 | 7.49 |
| 1000000 | crossing | Hybrid | 80.43 | 17.10 | 31.40 | 12.80 | 27.50 | 42.70 | 18.35 | 8.82 | 9.01 |
| 1000000 | crossing | Fine | 70.14 | 16.65 | 31.25 | 12.25 | 26.60 | 39.70 | 19.10 | 8.82 | 9.01 |
| 1000000 | crossing | Auto | 54.19 | 18.40 | 34.90 | 12.80 | 29.10 | 46.30 | 17.90 | 8.82 | 9.01 |
| 1000000 | mixed | Hybrid | 349.52 | 192.90 | 803.60 | 35.35 | 185.40 | 307.40 | 158.60 | 30.97 | 31.55 |
| 1000000 | mixed | Fine | 449.05 | 339.40 | 2531.65 | 60.15 | 424.85 | 1286.70 | 332.15 | 78.99 | 79.72 |
| 1000000 | mixed | Auto | 256.76 | 189.70 | 617.25 | 46.55 | 129.55 | 189.55 | 176.10 | 19.54 | 20.20 |
| 5000000 | dense | Hybrid | 1736.19 | 56.20 | 97.30 | 11.95 | 54.20 | 72.50 | 53.00 | 28.99 | 29.33 |
| 5000000 | dense | Fine | 1400.33 | 50.35 | 89.40 | 7.20 | 43.00 | 66.30 | 43.20 | 35.58 | 35.94 |
| 5000000 | dense | Auto | 787.58 | 41.10 | 67.90 | 6.45 | 42.70 | 58.55 | 41.55 | 35.58 | 35.94 |
| 5000000 | crossing | Hybrid | 807.00 | 23.70 | 45.15 | 16.70 | 44.00 | 68.30 | 23.65 | 44.08 | 44.46 |
| 5000000 | crossing | Fine | 637.26 | 24.35 | 46.20 | 16.90 | 43.45 | 65.00 | 21.95 | 44.08 | 44.46 |
| 5000000 | crossing | Auto | 676.20 | 24.10 | 44.30 | 20.15 | 43.35 | 63.65 | 22.40 | 44.08 | 44.46 |
| 5000000 | mixed | Hybrid | 1560.34 | 247.70 | 696.00 | 55.25 | 209.80 | 301.85 | 253.10 | 155.07 | 155.71 |
| 5000000 | mixed | Fine | 2768.11 | 483.60 | 2047.25 | 73.65 | 496.60 | 2049.80 | 575.30 | 394.76 | 395.63 |
| 5000000 | mixed | Auto | 1124.71 | 242.70 | 495.85 | 57.20 | 168.65 | 282.70 | 260.85 | 100.06 | 100.82 |

## Interpretation

At five million mixed curves Auto chose steps 1, 2 and 4 in 1632, 1636
and 1632 parents respectively. It retained 16.50 million IDs versus
27.07 million for Hybrid and 70.33 million for Fine. The median 4 by 4
lookup was close to Hybrid, with lower p95. Hybrid had slightly lower
small-window and post-edit 4 by 4 medians. Fine and Auto had identical
initial layouts on dense scenes. Crossing did not split any parents.
Timing differences in those cases should not be attributed to resolution.

Only the 100k dense run changed an existing subdivision's step, once
per repetition. The transition test forces size and density changes in
both directions. Frequent resizing costs remain unmeasured.
