# Raster Cache Extreme 0.1.0

TraceDraw's native renderer uses this local Rust library for decoded source tiles.
It reuses the existing lru dependency. The PNG reader, Deflate stream format,
colour conversion, document format and public rendering API are unchanged.

## Where it runs

1. The renderer selects a resolution level. Eligible desktop draws have a
   cancellation token, at least 64 million source pixels, an upright transform,
   no reduced-level sharpening and no stable pan tile. The selected level must
   have at least 16 million pixels. Crop, scale and memory guards still apply.
2. The image cache checks for a completed level with the same source buffer ID,
   level and dimensions. A hit draws from the original origin. A miss creates
   no decode job and continues to the tile store.
3. On a cold store the renderer reads PNG rows, generates the requested level
   and stages premultiplied tiles. It can read staged rows before compressed
   blocks reach temporary storage. Reserving space now checks the entire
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
Closing the process loses this cache.

## Reproducible checks

Run from the repository root.

```sh
cargo test --locked --manifest-path vendor/raster-cache-extreme/Cargo.toml
cargo test --locked -p tracedraw-render --lib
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
3. If cold scans dominate, generate a neighbouring reduced level during the
   same row pass under a shared budget. Test odd dimensions, transparency,
   interlacing, corrupt streams and cancellation. Keep the change only if it
   reduces repeated scans without delaying the first visible window.
4. If reopening dominates, prototype optional persistent tiles keyed by a
   strong source digest, pixel format, level and decoder version. Use private
   storage, atomic completion, corruption checks, quotas and explicit clearing.
   Reject partial or stale entries and verify recovery after interruption.
5. Consider GPU tile reuse only after CPU measurements isolate upload cost.
   Verify device loss, memory pressure, fallback rendering and identical
   sampling before enabling it. Run workspace and browser checks before release.
