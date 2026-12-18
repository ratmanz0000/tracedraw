# Wide Grid rollout for mesh overlays

## Current status

Kurbo Extreme exposes [Wide Grid](../vendor/kurbo/EXTREME.md#wide-grid)
as an optional index. The editor still uses `CubicBatch::visible_indices`.
No application speedup is claimed. The first proposed integration is limited
to selected mesh fill edges in [MeshGridCache](../apps/tracedraw/src/canvas.rs).
It leaves hit testing, selection, file formats, export and length calculations
unchanged.

## Integration steps

1. Keep the current path as the default behind an internal opt-in switch.
   Preserve the direct draw path for fewer than 64 edges, missing batches
   and invalid zoom. The existing 64-edge cutoff is for CubicBatch only.
   Choose any separate Wide Grid threshold from measurements on actual meshes.
2. Build an index only for a stable set of transformed page-space edges,
   outside the draw loop. For a persistent cache use
   `WideGrid::from_vec(width, batch.bounds().to_vec())`. This incurs one extra
   bounds copy. Do not keep a borrow of a batch inside its own cache entry.
   `batch.wide_grid(width)` is suitable for scoped comparisons. Avoid rebuilding
   on each frame. Count bounds, scratch buffers and the existing batch when
   checking the memory budget.
3. Keep the existing screen clip expansion for stroke, antialiasing and
   rounding. Convert the padded clip to page coordinates once. Use exactly
   that rectangle for both queries. Reuse a caller-owned result vector.
   The current draw method borrows the cache immutably. Arrange scratch
   storage at the caller or prepare candidate IDs before drawing.
4. In a validation build, compare the entire ordered ID sequence with
   `batch.visible_indices(area)` and keep drawing the baseline. Counts alone
   miss ordering errors. Never draw both sets. Bounding boxes are candidates,
   so preserve the existing final rendering and exact geometry checks.
5. Key the optional index by shape ID and geometry generation. Clear it
   whenever the batch is removed or rebuilt, including transform changes,
   undo, redo, deletion and empty meshes. A pan changes only the query.
   Zoom can invalidate tessellation without changing page-space bounds.
   Discard delayed build results from stale generations.
6. Initially rebuild after geometry changes. Only use `replace` when edge
   identity and order are stable and every changed bound is known. It
   changes the index alone. Keep the baseline batch current for fallback.
   If counts or order change, invalidate and rebuild.
7. Prefer the baseline when the index is missing, invalid, stale, too costly
   or still building. Never reuse the last frame's ID list as a fallback.
   A mismatch disables the optional path for that generation. Turning off
   the switch must discard the extra cache and restore baseline behavior.

## Gates before enabling

- Test empty, small, dense and sparse meshes, long crossings, negative
  coordinates, edge contact, invalid inputs, large coordinate offsets,
  viewport-wide searches and extreme zoom. Cover edge moves, transforms,
  insertion, deletion, undo and redo on a real document.
- Require identical candidate IDs in the same order and identical visible
  output. Check native and WebAssembly builds. Measure total frame time
  and p95 for pan, zoom, drag, initial build and rebuild, plus peak memory.
  Compare with the switch off on the same files. Keep the old path for
  workloads that regress.
- Run the workspace tests, frame timing suite, visual smoke and interaction
  tests before changing the default. This document describes future editor
  work. Library measurements do not satisfy these application gates.

## Known costs to measure

- A borrowed std index buffers sparse changes. Calling `bounds()` after
  edits or reaching the dense update threshold copies all rectangles.
  At five million rectangles this costs about 153 MiB plus the overlay.
  Use `bound(id)` for single-box reads. Without std, the first edit copies.
- Each side of the base grid is capped at 512 cells. Large negative offsets
  or geometry far outside the hinted square can concentrate data at the
  edges. Use representative page coordinates when profiling.
- Long boxes have up to 16 references on one level. Measure memory and
  candidate counts on drawings with long diagonals and thin strips.
- A single cell reports each ID. Dense queries can allocate a temporary
  bitmap. A reusable output buffer retains high-water capacity.
  Compare this case with the existing batch iterator on whole-page views.
- After moving large anchors away, maximum reach can remain conservative.
  This increases candidate checks without dropping results. Measure a fresh
  index against one after a long editing session.
- The 2^24 entry ceiling applies per index. Test the fallback without
  allocating another full copy of the document.

## Evidence and limits

The standalone harness uses precomputed rectangles. Its Wide prototype
reduced small-window lookup time on five million crossing curves from
14.15 to 5.50 microseconds versus Local. Retained index capacity increased
from 45.88 to 64.97 MiB. At 100,000 crossing curves Grid took 2.55
microseconds versus 3.00 for Wide. These are synthetic timings. The
library adds input checks and hierarchical cells for very large boxes.
It returns None above 2^24 bounds. Width is a hint, with coordinates
outside the grid mapped to edge cells. Repeated large overlapping queries
can cost more than a scan.

See [Fast and Wide measurements](fast-grid.md) and the
[reproduction commands](../tools/spatial-stress/README.md).
