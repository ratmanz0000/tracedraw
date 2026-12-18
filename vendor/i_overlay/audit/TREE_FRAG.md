# Tree and Frag dispatch experiment

Rust 1.97.0, release, default features. Times cover FloatOverlay construction
and intersection. Each run checks output count, unique placement and all
four corners outside the timer. These are synthetic pairs of rectangles.
Long rectangles are 16384 units wide and 8 high with rows 16 units apart.

* [Stock](tree-frag.csv) records the requested strategy. Above 16000
  post-merge edges, even Tree dispatches to Frag for splitting.
* [Forced](tree-frag-forced.csv) uses an isolated copy. In
  src/core/solver.rs guard the MIN_FRAGMENT_COUNT comparison with
  self.strategy != Tree. Both tables use seven repetitions per row.
* [Window](tree-frag-window.csv) compares stock (io-math) with the isolated
  copy (io-force-build) after changing the group length cap in local_split
  from 32768 to 131072. Only Frag and Auto are requested, so the Tree
  override is inactive. Seven repetitions through 32776 edges and three at
  100000. The larger cap permits up to four times as many scratch entries.

Run these examples in the corresponding standalone copy.

```sh
cargo run --release --locked --example math_audit -- tree-frag dense 100000 7
cargo run --release --locked --example math_audit -- tree-frag long 32776 7
cargo run --release --locked --example math_audit -- local long 100000 3
```

At 100000 long edges the wider limit reduced median Frag time from
926 to 54 ms for i32 and from 1577 to 75 ms for i64. The experiment
moves the threshold. It does not eliminate the fallback. Before production
use, measure memory and test crowded y intervals and groups above the new cap.
