# Spatial index stress benchmark

Run from this directory with Rust 1.97.0. This crate has a separate Cargo
workspace and uses the public Kurbo 0.13.1 package. It runs without the
application or any local patches. See the [measurements and methodology](../../docs/spatial-index-stress.md).

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --release --locked
cargo run --release --locked -- first
cargo run --release --locked -- second
cargo run --release --locked -- third
cargo run --release --locked -- fourth
cargo run --release --locked -- fifth
```

Each invocation prints CSV to standard output. The optional argument rotates
the order of Grid, Adaptive, Hybrid, Fine and RTree for every scene. Only the order changes.
Use the same CPU affinity for each run. The recorded runs used logical CPU 2.
Allow enough RAM for five million rectangles and the index.

Build and query timings report elapsed wall time. For each scene and index,
the query columns contain the median of 192 observations after warm-up.
The update columns summarize 1,000 batches. Hit columns are integer averages.
The two size columns measure retained index allocations. To reproduce the
[compact grid summary](../../docs/compact-grid.md), group the five CSV
files in results/compact by curves, scene and index, then
take the median of each numeric column independently.

The references columns count stored object IDs before and after the moves.
For RTree they count leaf entries only. Its separate owner array is included
in the memory measurement. The three original result files directly in
results preserve the earlier comparison without Hybrid and Fine.
See [automatic child resolution](../../docs/auto-grid.md) for the --auto suite comparing Hybrid, Fine and Auto.
See [local grid selection](../../docs/local-grid.md) for the --local comparison, BVH and the separate CubicBatch reference.
See [Fast and Wide measurements](../../docs/fast-grid.md) for the packed anchor and long-object benchmarks.
