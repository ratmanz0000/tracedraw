# Tree filtering and local sweep selection

The published Axis baseline is commit 14503a923. No application dependency or
public solver name changed. Tree uses a closed Y overlap test after the coarse
range query. Adjacent endpoints remain eligible. On 100000 long edges Tree
returned 139350800 pairs and 125000 reached the general intersection routine.

Frag keeps the directional strip path. Otherwise, for X-sorted components of
more than 32 edges, if every end X is strictly left of the start X eight places
ahead, at most seven successors can intersect. Small groups still use the
existing bounded scan. Other groups use sorted Y intervals. Above 32768 edges
the new Y sweep sorts local u32 IDs (4 bytes per edge plus vector overhead).
It also runs after rollback of a failed large strip sweep. A horizontal probe
can reject crowded groups early. Before emitting marks the algorithm checks
every interval against the start 16 places ahead. If that check fails, the
group goes to the grid. The existing grid fallback can still be expensive.
The scratch vector grows linearly and is reused across groups and snap passes.

## Results

[Summary](routes-summary.csv) with 680 rows. Below, median percentage change
of Compact relative to each build across 24 cases per solver, excluding long
edges to keep those outliers separate. Negative means less time or memory.
Layouts are dense, mixed, line, medium, angled and steep at 20k and 100k
edges on i32 and i64. Small differences can be noise.

| Baseline | Tree time % | Tree peak % | Frag time % | Frag peak % |
| --- | ---: | ---: | ---: | ---: |
| 901 | -25.8 | -0.1 | -22.4 | -15.8 |
| adaptive | -17.6 | 0.2 | -21 | -15 |
| local | -14.9 | 0.1 | 0.2 | -0.1 |
| direction | -21.7 | -0.1 | -4.1 | -0.4 |
| native | -22.9 | 0 | 4.4 | 0 |
| axis | -23.8 | 0 | -2.8 | 0 |
| wide | -20.8 | 0 | 2.5 | 0 |
| filter | -4.7 | 0.1 | 2 | 0.1 |

In the [long recheck](routes-repeat.csv) at 100k edges, Axis to Compact
Frag went from 1287.8 to 63.5 ms (i32) and 1893.9 to 91.0 ms (i64).
Peak working set fell from 508.1 to 19.9 MiB and 906.1 to 26.7 MiB.
Wide was faster here at 62.5 and 82.6 ms, but still falls back above
131072. Tree went from 2878.3 to 634.7 ms and 4445.0 to 700.8 ms.

[Paired Auto runs](routes-paired.csv) show regressions at one million
edges on dense and mixed inputs, up to 12.2% for mixed i32. At five
million, dense time changed by -0.4% and -8.7%, mixed by +4.6% and
+2.1% (i32, i64). Peak memory stayed within 0.1 MiB of Axis. Only Compact
ran the long layout at 1M and 5M because the older grids already used up
to 906 MiB at 100k and fragment replication grows with grid width.
Single 5M long runs took 4.18 and 5.52 seconds, with 795 and 1128 MiB peaks.

## Measurement boundaries

* [All versions](routes.csv) and [large Auto cases](routes-large.csv).
  Rust 1.97.0, Windows release, default features. The benchmark times
  FloatOverlay construction and intersection. A fresh process runs each
  solver and engine. The process peak working set sampled every 2 ms
  includes inputs, results and validation. This is not allocator usage.
* 901 is registry 9.0.1. Adaptive, Local, Direction and Native are earlier
  fork snapshots. Axis adds exact perpendicular crossings. Wide raises
  the Axis tuple limit to 131072. Filter adds only the Tree filter to Axis.
  Compact is the combined revision. In all isolated benchmark copies guard
  the count clause of is_fragmentation_required with self.strategy != Tree
  to force Tree above 16000. This leaves Auto unchanged. Production dispatch
  still uses Frag above 16000 when List is not selected.
* Use the same audit/main.rs and supporting audit Rust files for each build.
  Build math_audit in release mode and place executables under the names
  used by [routes.ps1](routes.ps1). Run that script from vendor/i_overlay
  with no switches, then separately with -Large, -Recheck and -Paired.
  Run [routes-summary.ps1](routes-summary.ps1) to aggregate. The summary
  takes medians of run medians and medians of process peaks independently.
  The main series uses three rounds at 20k, one elsewhere, three repetitions
  except one at 100k long. Large uses one run. Recheck rotates three rounds
  and Paired alternates four rounds. Raw results include timing spread.
* [Counters](routes-counters.csv) are separate from timings. Build with
  --features audit_counts, then run math_audit tree-frag long 100000 1 1.
  Mode 1 is Tree, 2 Frag, 3 Auto on i32. Add 4 for i64. The process-wide
  counters reset after each operation. X, Y, strips and grid count routed
  edges, axis counts direct perpendicular pairs, cross counts general calls.
* Every timing checks all expected corners and one-to-one shape placement.
  [Accuracy](routes-accuracy.csv) compares segments, polygons and fixtures
  reports row by row against the original archive baseline for 901 and
  Native for the forks. The fork retains 23 non-nearest snap results per
  engine and known extreme-scale i32 gap losses. Tests include exhaustive
  pair comparison and large endpoint contacts. 950 tests passed, 10 ignored.
