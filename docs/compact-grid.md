# Compact grids for repeated moves

The [standalone benchmark](../tools/spatial-stress/) compares the original
Grid, Adaptive and packed RTree with two compact variants. No editor code
or Kurbo API changes are involved. See the [baseline workload](spatial-index-stress.md)
for scene generation, timing boundaries and limitations.

## Findings

* At five million dense curves Fine stored five million IDs instead of
  Adaptive's 14,470,774. Retained storage fell by 60.7%. A 4 by 4 lookup
  took 31.0 instead of 59.7 microseconds, and moving 64 items took 28.5
  instead of 79.2. Build times varied. Grid was still fastest to construct.
* Hybrid used the least memory on dense scenes. Its small queries took
  9.7 microseconds at five million, compared with 4.9 for Fine and 5.9 for
  Adaptive. At 100,000 dense curves even Fine lost on initial small queries
  (2.3 versus 1.7 for Adaptive).
* On five million crossing curves both compact layouts used 44.08 MiB
  versus 53.79 for Adaptive. Fine built faster but 4 by 4 queries took
  18.5 versus 17.0 microseconds. Grid won on small queries at 6.9
  microseconds and used 154.46 MiB. Prefer Fine for repeated operations in
  large dense scenes and Hybrid when minimum retained storage is the goal.
  These synthetic results do not justify a universal default.

## Storage and correctness

Adaptive keeps a parent list after subdivision. Both compact variants release
that allocation, track the number of distinct members and reconstruct the
parent list from its children only when occupancy drops below 96. Medium
rectangles can span multiple children, so merging sorts and deduplicates IDs.

A rectangle up to 2 units wide and 2 units high has one entry, at its minimum
x and y. A query extends its lower edges by the largest short-object width
and height observed since construction, rounding outwards. If a rectangle
overlaps the query, its minimum x cannot be less than the query minimum
minus its width, and likewise for y. An exact overlap check on the original
rectangle rejects false positives. A historical maximum after a move can
increase the number of checks but cannot hide an overlap. Larger rectangles
retain overlap insertion. Objects spanning more than 32 units on either axis
use the separate coarse grid.

Hybrid keeps 2 by 2 child cells. Fine uses 1 by 1 child cells and direct
slot selection for short rectangles. Its bulk constructor groups objects by parent before splitting dense cells. Updates use incremental insertion. Both have 8 by 8 parents and split
above 256 members. Small cells trade more vector headers for fewer bounds
checks. The RTree implementation refits ancestors without reinsertion.

## How to read the tables

Five release runs on Windows x64, Rust 1.97.0, pinned to logical processor 2.
Each index occupied each run position once per workload. Each number is the
median of the five corresponding CSV entries. Search times include the exact
rectangle filter, restoring input order and deduplication. The two columns
for each window show times before and after 1,000 updates of 64 translations
each. Times are in microseconds except for construction in milliseconds.
The memory column measures retained index allocations before edits, including
spare capacity. It excludes common input bounds, output, temporary buffers,
stack and allocator overhead. Reference counts are object IDs stored in
cells or leaves. RTree also stores a reverse lookup for updates, included
in the memory metric.


### Dense clusters

| Count | Index | Build ms | 0.5 window before / after | 4.0 window before / after | Edit 64 | MiB | IDs |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 100000 | Grid | 2.8 | 2.6 / 1.6 | 26.3 / 13.7 | 10.1 | 0.86 | 119454 |
| 100000 | Adaptive | 8.5 | 1.7 / 1.2 | 36.2 / 19 | 16.5 | 1.83 | 289129 |
| 100000 | Hybrid | 5.1 | 3.8 / 2 | 19.9 / 10.1 | 6.7 | 0.58 | 100000 |
| 100000 | Fine | 4.9 | 2.3 / 1.1 | 15.9 / 8.5 | 5.4 | 0.71 | 100000 |
| 100000 | RTree | 23.1 | 1.6 / 101.9 | 16.1 / 116.9 | 7.9 | 1.53 | 100000 |
| 1000000 | Grid | 33.9 | 9.4 / 9.4 | 42 / 39.4 | 20.5 | 8.27 | 1194674 |
| 1000000 | Adaptive | 112.3 | 3.8 / 4.1 | 51.1 / 48.4 | 50.4 | 18.17 | 2894576 |
| 1000000 | Hybrid | 85.2 | 6.3 / 5.9 | 31.8 / 29.3 | 14.1 | 5.92 | 1000000 |
| 1000000 | Fine | 74.1 | 3.2 / 3.1 | 23 / 21.6 | 14.5 | 7.16 | 1000000 |
| 1000000 | RTree | 828.6 | 2.3 / 80.1 | 24.1 / 109.4 | 43.4 | 11.90 | 1000000 |
| 5000000 | Grid | 179.9 | 13.5 / 13.3 | 51.1 / 50.1 | 36.4 | 42.88 | 5975450 |
| 5000000 | Adaptive | 778.4 | 5.9 / 6 | 59.7 / 59.8 | 79.2 | 90.65 | 14470774 |
| 5000000 | Hybrid | 619.3 | 9.7 / 8.9 | 38 / 37.2 | 31.1 | 28.99 | 5000000 |
| 5000000 | Fine | 754.6 | 4.9 / 4.9 | 31 / 30.6 | 28.5 | 35.58 | 5000000 |
| 5000000 | RTree | 5079.4 | 3.4 / 33 | 27.6 / 61 | 60 | 62.41 | 5000000 |

### Long crossing curves

| Count | Index | Build ms | 0.5 window before / after | 4.0 window before / after | Edit 64 | MiB | IDs |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 100000 | Grid | 5.9 | 2.5 / 4.2 | 8.3 / 7.9 | 28.9 | 3.06 | 556515 |
| 100000 | Adaptive | 4.3 | 3.7 / 4.5 | 6.9 / 6.5 | 9.8 | 1.04 | 171099 |
| 100000 | Hybrid | 3.9 | 3.9 / 5.3 | 7.1 / 7.4 | 9.1 | 0.86 | 153811 |
| 100000 | Fine | 2.8 | 4 / 4.9 | 7 / 7 | 8.6 | 0.86 | 153811 |
| 100000 | RTree | 26.8 | 22.7 / 106.4 | 25.8 / 110.5 | 7.4 | 1.53 | 100000 |
| 1000000 | Grid | 96.7 | 4.7 / 6.2 | 13.7 / 13.6 | 78.4 | 31.96 | 5982648 |
| 1000000 | Adaptive | 53.5 | 9.5 / 9.9 | 13.1 / 13.5 | 21.3 | 10.57 | 1789155 |
| 1000000 | Hybrid | 46.7 | 9.9 / 10.2 | 14.5 / 14.7 | 18 | 8.82 | 1614745 |
| 1000000 | Fine | 35.1 | 10 / 10.2 | 14.4 / 14.1 | 18.1 | 8.82 | 1614745 |
| 1000000 | RTree | 837.2 | 79.9 / 189.8 | 88.1 / 198.6 | 39.2 | 11.90 | 1000000 |
| 5000000 | Grid | 651.7 | 6.9 / 8.4 | 17.9 / 17.7 | 108.1 | 154.46 | 30430155 |
| 5000000 | Adaptive | 392.8 | 13.6 / 13.8 | 17 / 16.9 | 33.5 | 53.79 | 9044290 |
| 5000000 | Hybrid | 325.7 | 13.8 / 14.3 | 17.7 / 18.5 | 30.1 | 44.08 | 8169290 |
| 5000000 | Fine | 203.2 | 13.9 / 14.1 | 18.5 / 18.4 | 32.3 | 44.08 | 8169290 |
| 5000000 | RTree | 3761.7 | 105.2 / 155.4 | 115.6 / 168.4 | 45.9 | 62.41 | 5000000 |

[Run instructions](../tools/spatial-stress/README.md) and [raw measurements](../tools/spatial-stress/results/compact/).
