# Two-level Tree and adaptive Frag

The library keeps the existing dispatch rules and entry points. Only isolated
benchmark builds force a Tree request above 16000 edges. Auto is unchanged.
The [previous methodology](ROUTES.md) describes historical snapshots.

## Invariants

* Tree uses 32 parent nodes of 32 leaves when there are at least 1024 edges
  and at least 4 of 32 probes span 128 successors in X. A short interval
  covers one or two leaves and is stored only at its lower leaf. A query
  scans from one leaf before its lower leaf to its upper leaf inclusive.
  Parent masks skip empty leaves. Longer intervals stay solely in the
  original tree. Expiration uses strict X separation. Every candidate
  still passes the closed Y test. The index is rebuilt after snapping.
* Frag first tries the directional sweep. Failed projections roll back
  before local search. In X order, edges reaching 8 or 16 successors cost
  one or three budget units. Reaching 32 successors vetoes this path.
  Starting with seven comparisons per edge and adding at most eight per
  unit bounds the forward candidate count by 11n for accepted groups over
  32 edges. The scan itself stops only at a strict gap.
* Both local directions handle perpendicular edges directly. Wide sorts
  interval tuples within 3 MiB of tuple storage. Compact sorts u32 IDs
  above that boundary. On 64-bit builds the last Wide group sizes are
  196608 (i32) and 131072 (i64). The cap is on tuples, not total memory.
  The exact forward window check still gates Y search. The grid remains
  the fallback for crowded intervals.

## Measurements

[Raw runs](hierarchy.csv), [paired Auto runs](hierarchy-paired.csv),
[summary](hierarchy-summary.csv), [diagnostics](hierarchy-counters.csv)
and [accuracy checks](hierarchy-accuracy.csv). The additional stages are
levels (Tree only), budget (also adaptive X and shared axis handling)
and hybrid (also Wide and Compact selection). The baseline is compact.

Median percentage changes for hybrid relative to each row. Negative is
better. The Tree and Frag columns cover seven layouts at 100k edges on
both engines. Auto covers dense and mixed at 1M and 5M. Memory is the
sampled peak working set of the entire process. These are the initial
series including repeated 100k cases. Auto single runs are noisy. Prefer
the separate paired Auto results below for comparison with Compact.

| Version | Tree time | Tree memory | Frag time | Frag memory | Auto time | Auto memory |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 901 | -31.6 | 0 | -29.7 | -16.6 | -15.6 | -13 |
| adaptive | -28.4 | 0.1 | -26.8 | -16.5 | -13.5 | -12.9 |
| local | -20.9 | 0.1 | -20.8 | -0.4 | -1.9 | 0 |
| direction | -31.2 | 0 | -28.9 | -0.1 | 5.9 | 0 |
| native | -26 | 0.1 | -3.9 | -0.1 | 6.9 | 0 |
| axis | -30.7 | 0.1 | -10.3 | -0.1 | 9.9 | 0 |
| wide | -26.4 | 0 | -3.9 | 0.1 | 18.9 | 0 |
| filter | -7.1 | 0.1 | 1.1 | 0 | 14.1 | 0 |
| compact | -2.8 | 0.1 | -3.5 | 0.1 | 14.7 | 0 |
| levels | -1 | 0.1 | -1.6 | 0.1 | 11.5 | 0 |
| budget | -0.2 | 0 | -0.9 | 0 | 3.2 | 0 |

On 100k long edges the Tree candidate count fell from 139350800 to
10740752 and 125000 pairs reached general intersection in both cases.
The five-round Tree medians fell from 527.5 to 117.9 ms for i32 and
570.2 to 135.0 ms for i64. Frag changed from 61.2 to 61.2 ms and
84.8 to 81.6 ms. Mixed Frag i64 regressed from 50.1 to 58.6 ms.

## Reproduction

Use separate archive copies and the same math_audit executable source
for each stage as in ROUTES.md. Run audit/routes.ps1 -Hierarchy followed
by audit/routes.ps1 -Hierarchy -Paired and audit/routes-summary.ps1 -Hierarchy
from vendor/i_overlay. Each process measures one solver and engine. At
100k, use three iterations except one on long edges. Compact and the
three new stages rotate across four further rounds on long, dense, mixed
and angled layouts. The large series uses one iteration per case, and
only the four recent stages run long edges at 1M and 5M to avoid the
old grid replication cost. The paired series alternates Compact and
Hybrid for four rounds. All timings include output construction.
Geometry validation runs after timing. Counters use a separate build
with audit_counts enabled. Accuracy reports matched their reference
in all 36 checks. Inherited snapping deviations and i32 gap limits remain.

## Paired Auto medians

| Layout | Edges | Engine | Compact ms | Hybrid ms | Change % | Compact MiB | Hybrid MiB |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| dense | 1000000 | i32 | 432.967 | 452.851 | 4.6 | 139.885 | 139.955 |
| dense | 1000000 | i64 | 563.737 | 646.968 | 14.8 | 198.193 | 198.188 |
| mixed | 1000000 | i32 | 522.405 | 422.633 | -19.1 | 139.957 | 139.961 |
| mixed | 1000000 | i64 | 724.713 | 539.469 | -25.6 | 198.174 | 198.168 |
| long | 1000000 | i32 | 826.112 | 723.205 | -12.5 | 161.023 | 161.092 |
| long | 1000000 | i64 | 1077.141 | 1007.859 | -6.4 | 227.053 | 227.049 |
| dense | 5000000 | i32 | 2418.014 | 2246.84 | -7.1 | 682.471 | 682.494 |
| dense | 5000000 | i64 | 3661.948 | 3446.86 | -5.9 | 973.746 | 973.797 |
| mixed | 5000000 | i32 | 1893.801 | 1909.539 | 0.8 | 682.514 | 682.492 |
| mixed | 5000000 | i64 | 2909.483 | 2822.008 | -3.0 | 973.818 | 973.826 |
| long | 5000000 | i32 | 3563.912 | 3458.527 | -3.0 | 795.516 | 795.545 |
| long | 5000000 | i64 | 4982.979 | 4728.081 | -5.1 | 1127.811 | 1127.793 |

The standalone library suite passed 954 tests, with 10 ignored. This
benchmark uses synthetic rectangles. Map rendering and bitmap loading
are outside the measured operation.
