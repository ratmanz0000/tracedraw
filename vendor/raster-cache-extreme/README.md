# Raster Cache Extreme 0.1.0

The Maps integration retains dynamic disk and memory budgets, virtual mip levels,
background prefetch and phase-aware pan sampling. The measurements and fixed
limits below describe the standalone reference implementation on 23e5a12 with
the adaptive patch applied. They do not measure the integrated application.

## Reference implementation

TraceDraw's native renderer uses this local Rust library for decoded source tiles.
It reuses the existing lru dependency. The PNG reader, Deflate stream format,
colour conversion, document format and public rendering API are unchanged.

## Where it runs

1. Stable Pan and ordinary page draws share immutable source levels by
   SharedBytes identity and resolution. Rendered page tiles still belong to
   their document snapshot, so vector changes repaint the page while leaving
   the underlying source available. Eligible desktop window draws have a
   cancellation token, at least 64 million source pixels, an upright transform,
   no reduced-level sharpening. The selected level must
   have at least 16 million pixels. Crop, scale and memory guards still apply.
2. The image cache checks for a completed level with the same source buffer ID,
   level and dimensions. A hit draws from the original origin. A miss creates
   no decode job and continues to the tile store.
3. For a new store the renderer checks finer resident images and tile stores
   first. The image cache can also reconstruct a full level from equal or
   finer tiles. Both directions stream rows through the existing mip filter.
   Sequential reads borrow resident tiles and bypass LRU insertion on misses.
   This preserves the working viewport when reducing a large image.
   On a cold store the renderer reads PNG rows, generates the requested level
   and stages premultiplied tiles. It can read staged rows before compressed
   blocks reach temporary storage. The stripe writer retains tiles already
   viewed during that interval so repainting a vector does not have to
   inflate the same pixels from disk. Reserving space checks the entire
   eviction plan first. An infeasible reservation leaves every store intact.
   A later I/O failure can still invalidate a build.
4. The library shares a pending decode slot between readers. A completed hit
   promotes the tile. A miss normally evicts the least recently used tiles in
   constant time per eviction. Pending slots are skipped. When no space can
   be reclaimed the requesting reader can decode without retaining its result.
5. The renderer assembles the requested rectangle and samples it with the
   existing transform and blend mode. Web rendering bypasses this library.
   Set TRACEDRAW_BITMAP_TILES=0 before startup for a full-level comparison.

## Memory and disk

A full 256 by 256 RGBA tile takes 256 KiB. Count the tiles intersecting the
source window and allow one extra row and column on each side. This changes
the allowance without prefetching. The target ranges from 32 to 160 MiB and
uses up to one sixteenth of the smaller available physical and commit budgets
above the 32 MiB floor. Unknown availability keeps the floor.

Up to eight stores share a 256 MiB decoded tile target. Other levels can shrink
when the current window grows. Readers, pending work, full decoded levels,
staging and window buffers can consume additional RAM. Temporary compressed
stores retain the existing 768 MiB per store and 2 GiB aggregate limits.
Small strips retain the previous active allowance within the headroom limit.
Closing the process or calling clear_kept_memory releases retained stores.
Active readers may finish with their own references.

## Reproducible checks

Run from the repository root.

```sh
cargo test --locked --manifest-path vendor/raster-cache-extreme/Cargo.toml
cargo test --locked -p tracedraw-render --lib
cargo test --locked -p tracedraw-render --lib stable_pan_reuses_source -- --ignored --nocapture
```

The repeated_4k_window_reuses_real_deflate_tiles test uses a synthetic
4096 by 2304 store, a shared compressed block and an aligned 3840 by 2160
window. Both policies use the same LRU so the comparison isolates capacity.
The adaptive run supplies 1 GiB of available memory.

| Policy | First misses | Second misses | Second hits |
| --- | ---: | ---: | ---: |
| Fixed 32 MiB | 135 | 135 | 0 |
| Adaptive 46.75 MiB | 135 | 0 | 135 |

Moving right by 256 pixels needs nine new tiles. Returning adds zero misses.
These are tile requests. Cold file opening, frame time and memory peaks need
separate measurements. The test bypasses application eligibility checks.

## Native integration check

The explicit 64 MP test uses an 8000 by 8000 generated grayscale PNG and
compares Stable Pan with ordinary page rendering at every step. It pans
768 pixels, changes scale from 100% to 25% and 12.5%, returns to 100%,
changes a vector fill and restores the original snapshot. It checks the
visible edit, pixel equivalence, one source PNG read across both paths and
zero additional inflations for the warm vector edit and restore.

Create a tracedraw_render::RasterProbe with a reference to the SharedBytes
before rendering. Compare snapshot() values between steps. Probes for the
same buffer share counters while active. No pixels are retained by a probe.
The two PNG read counters count decode starts in the image and tile caches.
Inflations count compressed tile reads, including sequential mip generation.
Stable draws count actual bitmap draws, excluding page cache hits. Window
counts include completed image hits and clipped draws. These counters do
not measure OS file reads or import time.

A finer level cannot be recovered from coarser pixels. A missing finer
source, replacement buffer, eviction, failed build or concurrent cold
request through another path can still require a new PNG decode.

## Single-pass native pyramid

The tile writer shares each completed RGBA stripe by reference with one
reduction worker. It feeds two successive MipRows filters and writes
independently compressed stores. No full parent image is allocated. Pending
levels share the existing row notifications and become complete only after
the primary scan succeeds and every expected block is present. An optional
write failure leaves the primary usable.

The policy stops at two additional levels, below four million pixels,
at a resident level or when the eight slots or 2 GiB disk reservation
would be exceeded. Extra levels cannot evict another source. Each has an
enforced file cap of five bytes per pixel plus 1 MiB, up to 768 MiB.
The queue for source stripes is shortened to leave room for filter state.
The two smaller stripes and filter rows still require working memory.
### Adaptive background work

TRACEDRAW_BITMAP_PYRAMID selects 0 for on demand, 1 for the fixed single
pass or 2 for adaptive processing (default). The adaptive worker uses the
smaller of free physical memory and commit headroom, divided by 32 and
clamped to 12 through 48 MiB. Unknown headroom uses the lower bound.
This is a scheduling target for source stripes, not a total memory limit.
When three stripes do not fit or at most two logical CPUs are available,
the writer waits for the reducer to release its stripe before receiving
another. The decoder can publish the next rows while both workers run.
Otherwise up to two extra stripes can queue. A failed reducer disconnects
the acknowledgement channel so the primary writer can finish.

The adaptive filter processes four RGBA outputs at a time. Signed 16-bit
arithmetic preserves the original rounding, alpha clamp and edge handling.
Each writer reuses its Deflate encoder and assembles one contiguous tile
per write. When at least 512 MiB of headroom is available, the writer
retains up to four tiles per windowed child level near the projected centre
of the initial viewport. That adds at most 2 MiB within the existing LRU
budget. A zoom to a different location can still need disk reads.

With the same headroom, a final child fitting in 32 MiB can be assembled
as contiguous pixels during the background pass. In this case the writer
also waits for stripe release. After validation the image cache accepts the
buffer only if there is room without eviction and there is no competing
builder or existing entry. If declined, the renderer can read the tiled
copy. This trades extra memory on smaller sources for faster zoom. A
400 MP source at level zero produces 100 and 25 MP children, both too
large for this handoff.

### Reproduction on Windows

From the workspace root use the test executable printed by Cargo.

```powershell
$env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '16'
cargo test --locked --release -p tracedraw-render --lib --no-run
./vendor/raster-cache-extreme/measure-pyramid.ps1 -Binary $binary -Rounds 6
```

Set $binary to that executable's path before the last command. The script
cycles through all six policy orders and starts a fresh process per sample.
An independent process generates one indexed PNG per size with coloured
parcels and crossing lines. All policies read the same file. Timing starts
after the compressed PNG is in memory. FirstUs measures the first 512 by
512 source window. ColdUs includes completion of the initial store and
its optional levels. TotalUs covers levels 0, 1, 2 and a return to 0.
ZoomUs includes the requests after the initial build, the return and
the window checksum work. It does not time a whole UI frame.
Below 16 MP the renderer requests the full level through Image Cache.
PeakBytes samples the OS process peak working set every 20 ms, including
file input and excluding fixture generation. DiskBytes counts retained compressed payloads.
Inflations counts individual Deflate reads. The test requires one source
decode and checks the restored window. The runner compares sampled pixel
checksums across processes for all pixels of each measured window. These
measurements exclude UI and GPU work.

### Three-policy measurements on Windows

Medians of six runs in each case. The [54 raw samples](adaptive-results.csv)
use one optimized renderer test binary with 16 codegen units. Each order of
the three policies occurs once per size. Timing excludes importing the PNG
and generating the input. Each process decoded its source only once.

| MP | Policy | First ms | Initial build ms | Zoom and return ms | Total ms | Peak MiB | Disk MiB | Inflations |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 | On demand | 13.54 | 460.27 | 633.19 | 1110.38 | 59.14 | 11.40 | 1274 |
| 64 | Fixed | 15.27 | 801.63 | 52.40 | 858.71 | 55.28 | 14.28 | 68 |
| 64 | Adaptive | 15.55 | 416.75 | 2.35 | 419.07 | 47.87 | 14.28 | 1 |
| 100 | On demand | 14.86 | 629.54 | 971.38 | 1595.79 | 53.23 | 17.85 | 1994 |
| 100 | Fixed | 16.48 | 1017.91 | 62.48 | 1082.00 | 48.55 | 22.36 | 104 |
| 100 | Adaptive | 17.55 | 791.02 | 2.73 | 793.76 | 63.60 | 22.36 | 0 |
| 400 | On demand | 29.86 | 2151.22 | 4045.15 | 6200.47 | 69.99 | 89.30 | 7837 |
| 400 | Fixed | 32.37 | 3977.06 | 6.56 | 3985.75 | 103.42 | 89.30 | 8 |
| 400 | Adaptive | 33.76 | 2718.18 | 2.26 | 2720.58 | 88.27 | 89.30 | 1 |

Compared with the fixed pyramid, the adaptive build at 400 MP reduced
initial completion time by 31.7% and peak working set by 14.6%. The
first visible window was 1.4 ms later. At 100 MP the full-level handoff
increased peak working set by 15 MiB. The on-demand path still used the
least memory at 400 MP. Zoom measurements use the same upper-left region
at each scale, favouring retained tiles. These synthetic results cannot
predict the response time for arbitrary pans, photographs or a UI frame.
Individual medians need not add up to the median total.

### Earlier two-policy results on Windows

Medians of five optimized runs per case, in batches of three and two,
with 16 release codegen units. See [all 30 samples](pyramid-results.csv).
The policy column in the CSV is Pyramid, 0 for on demand and 1 for single
pass. First and initial build times overlap. Zoom is the median of TotalUs
minus ColdUs per sample. Individual column medians need not sum to total.

| MP | Policy | First ms | Initial build ms | Zoom and return ms | Total ms | Peak MiB | Disk MiB | Inflations |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 | On demand | 11.4 | 446.3 | 581.0 | 1084.2 | 59.0 | 11.4 | 1274 |
| 64 | Single pass | 13.8 | 644.8 | 42.6 | 687.4 | 55.1 | 14.3 | 68 |
| 100 | On demand | 15.5 | 621.8 | 985.1 | 1600.7 | 53.2 | 17.9 | 1994 |
| 100 | Single pass | 14.6 | 1207.0 | 66.0 | 1277.1 | 48.5 | 22.4 | 104 |
| 400 | On demand | 30.0 | 1915.7 | 4119.4 | 5966.5 | 70.0 | 89.3 | 7837 |
| 400 | Single pass | 32.2 | 3756.6 | 5.5 | 3762.9 | 99.2 | 89.3 | 8 |

All cases read the PNG once. The checksum covers the same upper-left
region of the generated pattern across sizes. Full odd-sized transparent
levels are compared byte for byte in a separate regression test.
The initial build takes longer because it completes two extra levels.
At 400 MP this costs about 29 MiB more peak working set. At 64 and
100 MP the smallest full level also has an additional temporary tile
store. At 100 MP the total times overlap and one of five paired trials
favoured on-demand construction. Use representative inputs to evaluate
single-scale viewing or photographs before extrapolating these results.

## Next steps and acceptance criteria

1. Record cold open, first visible frame, second frame, short pans, long pans,
   zoom out and back, vector edits and reopen on 64, 100 and 400 MP maps.
   Record p50 and p95 latency, PNG scans, tile hits, bytes read and written,
   peak resident memory and commit. Compare identical viewport traces with
   the previous revision on the same machine, including low memory.
2. Trace misses by source replacement, level change, cancellation, capacity
   and disk failure. Check whether small redraw strips prematurely shrink the
   active allowance. Require zero new scans for unchanged resident levels
   across vector edits and byte-identical output at fractional zoom and seams.
3. Evaluate the two-level policy on real maps, including photographic
   content, cold opens without zoom, low memory and rapid cancellation.
4. If reopening dominates, prototype optional persistent tiles keyed by a
   strong source digest, pixel format, level and decoder version. Use private
   storage, atomic completion, corruption checks, quotas and explicit clearing.
   Reject partial or stale entries and verify recovery after interruption.
5. Consider GPU tile reuse only after CPU measurements isolate upload cost.
   Verify device loss, memory pressure, fallback rendering and identical
   sampling before enabling it. Run workspace and browser checks before release.
