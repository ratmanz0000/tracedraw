# Local Frag sweep

Native adds checked-width u128 intersection arithmetic and reusable grid
buffers to [Direction](DIRECTION.md). The [axis patch](audit/frag-axis.patch)
is already included here. It applies to Native from the repository root.
After closed bounding boxes overlap, perpendicular horizontal and vertical
segments meet at the vertical x and horizontal y. Only interior points need
split marks. Other pairs use the existing intersection solver.

The [first comparison](audit/sweep-comparison.csv) used six rotating rounds
of three runs. The [recheck](audit/sweep-recheck-summary.csv) alternated
Native and the patch for ten rounds of five runs. Times are milliseconds.
Each configuration uses the median of round medians. Negative percentage
changes indicate shorter times. The recheck covers Frag and Auto with
i32 and i64 on synthetic rectangle intersections.

| Layout | Input edges | Faster configurations | Median time change vs Native |
| --- | --- | --- | --- |
| Dense | 10000, 16000, 20000, 100000 | 13 of 16 | -7.25% |
| Long | 10000, 16000, 20000 | 12 of 12 | -7.25% |

Dense Frag i32 at 20000 edges took 6.3% longer. The first comparison gave
different magnitudes, especially for long edges. Timing varies with system
load. These measurements do not predict application frame times.
The segments, polygons and fixtures reports matched Native, including the
known snapping and coordinate limits described in [Adaptive](ADAPTIVE.md).

Run from this directory with Rust 1.97.0.

```sh
cargo test --workspace --locked
cargo run --release --locked --example math_audit -- local dense 20000 5
cargo run --release --locked --example math_audit -- local long 20000 5
```
