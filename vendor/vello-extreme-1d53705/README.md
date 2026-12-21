# Vello Extreme · 0.2.0E

**Vello Extreme is an experimental Rust rendering engine for large vector maps, built on [Vello Hybrid](https://github.com/linebender/vello/tree/7073a85d61ee099d1d3595651ddf92302b074348/sparse_strips/vello_hybrid).** Its main task is deciding which parts of a map need drawing when the camera moves. It can reuse finished GPU pixels, prepare neighboring tiles during idle time and select geometry at the scale of the current view.

This repository distributes a standalone Rust library. The host owns the map, window and event loop. The [Vello authors](https://github.com/linebender/vello/graphs/contributors) provide the rasterizer. Vello Extreme has its own codebase and release cycle. The E in 0.2.0E stands for Extreme. The Cargo package version is 0.2.0.

[Architecture](#what-we-built-around-vello) · [Integration](#use) · [Measurements](BENCHMARKS.md) · [Authors and licenses](#authors-and-licenses)

## What we built around Vello

The comparison below uses the **Hybrid** renderer in the [Linebender Vello repository](https://github.com/linebender/vello), specifically [the revision shipped as vello_hybrid 0.2.0](https://github.com/linebender/vello/tree/7073a85d61ee099d1d3595651ddf92302b074348/sparse_strips). The [manifest](Cargo.toml) uses the published `vello_hybrid` and `vello_common` crates unchanged with wgpu 29. There are no patches to the upstream source tree. The separate compute-based `vello` renderer and `vello_cpu` are outside this comparison.

| Stage | What Vello Extreme adds | Where to inspect it |
|---|---|---|
| Map selection | Two grids, 64 × 64 and 8 × 8, index painted bounds. Bit masks merge candidate sets without changing paint order. A local camera query accounts for a two-pixel margin and either Y-axis direction. | [Index and tile queries](src/index.rs) |
| Long open strokes | Bounding boxes for blocks of 32 segments accelerate clipping of eligible long polylines. The fallback checks Bézier control hulls against the expanded viewport. Four neighboring segments on either side protect joins. | [Block selection](src/index.rs) and [stroke clipping](src/clip.rs) |
| Detail at different scales | Optional, precomputed centerline approximations at three scale limits. A chord replaces a run only if its control points stay within the error bound and progress along the chord without folding back. | [Curve detail](src/lod.rs) |
| Camera history | Keep several full views. Rank matching views by the number of reusable pixels after edits. Preserve the fractional pixel origin to avoid a silent change in antialiasing. | [View selection and damage](src/anchors.rs) |
| Incremental rendering | Split uncovered regions into map tiles. Prepare missing scenes on persistent workers, submit them from the caller thread and keep their RGBA textures. Protect active tiles from eviction. | [Tile cache and worker pipeline](src/tiles.rs) |
| Navigation | Predict a bounded camera step or prepare tiles in every direction. A completed neighborhood can be packed into one texture so a covered pan needs one GPU copy. A cache-only request leaves the target untouched on a miss. | [MapRenderer](src/lib.rs) and [texture packing](src/tiles.rs) |
| Continuous zoom | Optional retained scale levels and bilinear previews let a host display a temporary image while an exact view is pending. | [Preview and zoom pyramid](src/levels.rs) |

### Color matrices on wgpu 30

The Windows hardware canvas with `vello-draft` can apply up to eight
visible inversion, desaturation and channel mixer stages to a supported
opaque page-sized PNG. The shader runs at the original resolution.
Reduced levels use the filtered image. Unsupported scenes keep the CPU
renderer. Set `TRACEDRAW_EXTREME_MATRIX=0` before starting TraceDraw to
disable this path independently of experimental mixed rendering.

### What remains upstream

The [Hybrid Scene](https://docs.rs/vello_hybrid/0.2.0/vello_hybrid/struct.Scene.html) still processes the submitted paths on the CPU. The upstream [stroke and fill implementation](https://docs.rs/vello_hybrid/0.2.0/src/vello_hybrid/scene.rs.html) generates sparse strips. Hybrid's GPU renderer and shaders still handle drawing, coverage, blending and compositing. The original path rasterization algorithms, shader code, paint model and graphics drivers are unchanged.

**Map tiles and sparse strips serve different purposes.** A map tile stores finished RGBA pixels for reuse across frames. Sparse strips are an internal representation used by Vello to rasterize geometry. On a tile miss, Vello Extreme asks the host for that tile's scene and passes it to Hybrid. On a complete hit, it can skip path processing and rasterization altogether.

The host decides whether to use the spatial index, stroke clipping and level-of-detail helpers. A callback that scans every command will still scan the entire map on each miss. The renderer does not infer edits or automatically simplify arbitrary artwork.

## What changes

| Operation | Full redraw using Vello Hybrid | MapRenderer |
|---|---|---|
| First view | Prepare and rasterize the full scene | Same work plus one GPU texture copy |
| Pan at fixed scale | Rebuild the view | Copy the overlapping part of a retained image and draw exposed tiles |
| Return to a retained view | Application decides what to retain | Restore the exact texture if the view matches |
| New zoom or fractional origin | Rebuild the view | Draw a new full view unless a matching anchor exists |
| Edits | Rebuild the affected scene | Pass painted damage to `invalidate_region`, or clear the full cache |

The comparison is with a full-redraw caller. Vello itself lets applications choose a reuse strategy. The default backend uses Hybrid 0.2.0 with wgpu 29. The optional [vello_gpu 0.5.0](https://docs.rs/vello_gpu/0.5.0/vello_gpu/) backend uses wgpu 30. Its adapter creates the renderer when the queue first becomes available. Use `default-features = false, features = ["wgpu30", "vulkan", "gles"]` for that backend. Import GPU types from `vello_extreme::wgpu` to keep the device and queue compatible.

Repeated labels can share a single immutable path through `Cmd::from_shared`. Use `translated_fill` to index a copy at a new position and apply the same translation when drawing. The path remains in local coordinates. Strokes keep page coordinates for clipping.

## Use

```toml
[dependencies]
vello-extreme = { git = "https://github.com/ratmanz0000/vello-extreme.git", branch = "main" }
wgpu = { version = "29", features = ["vulkan", "gles"] }
```

For OpenGL enable the wgpu `gles` feature and select `Backends::GL` when creating the instance. The host supplies a device, queue and single-sampled 2D RGBA8Unorm target with one mip level and COPY_SRC, COPY_DST and RENDER_ATTACHMENT usage. Keep the renderer alive between calls.

```rust
use vello_extreme::{Camera, Error, MapRenderer, Work, kurbo::{Affine, Rect, Shape}, peniko::Color, wgpu};

fn frame(renderer: &mut MapRenderer, device: &wgpu::Device, queue: &wgpu::Queue,
         target: &wgpu::Texture, view: Camera) -> Result<Work, Error> {
    renderer.render(device, queue, target, view, |scene, _, _, local| {
        scene.set_transform(Affine::translate((local.x, local.y)) * Affine::scale(local.zoom));
        scene.set_paint(Color::from_rgba8(40, 120, 180, 180));
        scene.fill_path(&Rect::new(0., 0., 500., 250.).to_path(0.1));
    })
}
```

Create the renderer once with `MapRenderer::new(device, target)?`. See the [shared setup and pixel checks](tests/common/mod.rs) used by the [Vulkan](tests/vulkan.rs) and [OpenGL](tests/opengl.rs) tests. The draw callback must be deterministic, use the supplied local camera and handle different surface sizes. It can run on two worker threads. GPU completion is asynchronous.

## Geometry and caching

For interactive navigation, call `renderer.prepare_pan(device, queue, target, view, radius, draw)` after an exact full view has been displayed. Each idle call prepares up to two tiles around the view. Stop when it returns zero or user input resumes. A radius of 64 px covers small drags. Larger radii are capped at one tile. The last call can pack the tiles and center into a single texture if the budget permits. A smaller request for another pixel phase keeps the larger packed view. Any edit drops that packed texture.

Preparation is opt-in and synchronous. Avoid draining it on the input thread. A full neighborhood can cost hundreds of milliseconds. If it exceeds the tile capacity, reduce the radius. During interaction, `renderer.try_cached(device, queue, target, view)?` returns `Some(work)` only for a complete frame. On `None` the target is unchanged. Schedule `prefetch` or `render` before presenting the new camera. The ordinary `render` path still draws misses synchronously.

- `MapRenderer` selects the compatible retained view with the largest reusable area. An exact view wins over a more recent, distant view. Integer moves copy the overlap and draw the exposed tiles. The renderer keeps finished RGBA tiles. One submission combines all hit copies. New tiles each need a separate submission because the underlying renderer reuses staged buffers.
- `MapRenderer::with_options` lets you set a texture payload ceiling (128 MiB by default), the number of full views (up to three by default), and zero to two persistent workers. A value below two selects serial execution. Set `Options::visible_commands` to an estimated count at creation for a density-based grid of 256, 384 or 512 px. Zero selects 384 px. This is a per-viewport choice. Budget accounting includes 2 px guard bands, excludes allocator overhead, temporary buffers, the target and separately constructed helpers. Insufficient space for one view and its worst-case tile set returns `Error::Budget`.
- For local edits, call `renderer.invalidate_region(old.union(new))` with painted bounds in world coordinates before zoom and translation. Include stroke extent and effects. The library adds 2 px for antialiasing. For a Y-up drawing, negate and reorder Y bounds first. Invalidate each separate preview or scene cache too. Unknown damage requires full invalidation.
- During idle time, pass the output of `Camera::predict` to `MapRenderer::prefetch`. This extrapolates one step at fixed zoom and prepares at most two missing tiles. It performs CPU work synchronously and submits GPU work without changing the display target. Skip it when the frame budget is exhausted.
- `ZoomPyramid` retains an optional bounded history of exact source images by zoom octave. It can display continuously scaled, bilinear previews if the requested view fits inside a saved source at up to 2× magnification. It returns false when no source covers the viewport. Only feed it exact frames and replace previews promptly.
- `Index` uses 64 × 64 and 8 × 8 grids. Bit masks preserve paint order and remove duplicate candidates. Inside the render callback use `index.query_tile(local, width, height, y_up)` with its local camera and dimensions. This includes a two-pixel guard. For manual queries supply a normalized world-space query rectangle with an antialias margin, and check the returned bounds. Stroke padding assumes a miter limit of four.
- `Lod` tests original Bézier control points against a chord and rejects folds. The convex hull property bounds centerline error to 1/64 px at level limits 0.5, 1 and 2 pixels per world unit. Above 2 it uses the source. Use this only for simple open strokes. The bound does not cover paint, dash phase or joins.
- `Preview` applies a transient bilinear translation to the previous exact frame. Thin lines can blur. Always replace it with a fresh exact frame. `SceneCache` is a separate CPU scene history. The caller opts into these helpers, the index and LOD independently.

Use solid vector paints. External textures, mutable resources, filters extending across tile edges, changing rotation and automatic edit tracking are outside the tested scope. Recreate the renderer on resize, format or device changes. Call `invalidate()` when content, styles or other camera parameters change.

## Tests and measurements

### Experimental map APIs in this checkout

* Start with `stage_pan` while the camera is stationary. It keeps a small guard in separate tiles. Once two camera positions are known, pass the observed change in screen coordinates to `prepare_pan_directional` with a larger radius. Both calls take the original retained camera as the center. Repeat only while idle. The new guard expands on the exposed sides and can reuse staged tiles. The first pan in the opposite direction may miss. Use `prepare_pan` when the direction is uncertain.
* `Lod::roads` merges up to four adjacent chords of an open centerline. Each candidate is checked against the original control points at the same tolerance. Use this for draft solid strokes. Keep original geometry for output and editing.
* `gpu_stroke::expand` accepts an ordered slice of commands and a maximum zoom. It computes subdivision counts, normals and miter offsets in WGSL. It reads the outlines back to the CPU for ordered filling by Hybrid. Use a nonzero fill for each returned outline and the original stroke for unsupported entries. Only use it for simple open solid strokes with butt caps and a miter limit of four. Regenerate after geometry or stroke changes or above the chosen zoom. Initialization, synchronization and readback can outweigh savings. This API is experimental and requires a native compute-capable adapter.
* `composite_over` combines matching premultiplied RGBA8 surfaces without resampling. It checks both byte lengths before writing.

### Running the checks

```sh
cargo run --locked --release --example pan
cargo test --workspace --locked --release
cargo test --locked --release --test vulkan --test opengl -- --ignored --test-threads=1
```

[Benchmark notes](BENCHMARKS.md) cover the public benchmark and the separate map tests. No application frame-rate guarantee is implied.

## Research directions

These are experiments to evaluate. The current release does not implement the papers below.

| Question | Proposed comparison | Research |
|---|---|---|
| Can we prepare fewer unused tiles? | Compare the current symmetric neighborhood with a rectangle biased toward recent camera velocity. Limit preparation by measured tile cost. Include stops, reversals and unexpected zooms. | [Sun, Xie and Yu, RmdnCache](https://doi.org/10.1109/TVCG.2024.3410091) studies view prediction in 3D. [HyDRA, 2026](https://arxiv.org/abs/2605.08908) explores deadlines and reuse in accelerator caches. Both require adaptation to 2D navigation. |
| Can long roads use fewer vertices at the same tolerance? | Compare the current chord test with global polyline simplification on open polylines. Check preprocessing cost, vertex count, joins and rendered pixels. | [Abdullahad and Storandt, SEA 2026](https://doi.org/10.4230/LIPIcs.SEA.2026.1) study simplification under the Fréchet distance. Their metric differs from our centerline test. |
| Can repeated symbols stay sharp at unseen scales? | Test analytic coverage on simple quadratic glyph outlines. Compare against Hybrid across scale, transparency and fill rules. This would require a separate rendering path. | [Matt DesLauriers, Windfoil, 2026 preprint](https://arxiv.org/abs/2610.02468) derives closed-form coverage for quadratic contours. |

Measure preparation time separately from visible frame time. Report cold misses, warm p95, memory, tile boundaries and alpha. Results from other renderers do not establish a speedup here.

## Authors and licenses

- [ratmanz0000](https://github.com/ratmanz0000) and the [Vello Extreme contributors](https://github.com/ratmanz0000/vello-extreme/graphs/contributors) maintain this library under the [MIT license](LICENSE).
- [The Vello authors and contributors](https://github.com/linebender/vello/graphs/contributors) and the [Linebender community](https://linebender.org/) created and maintain Vello. The upstream [Vello Hybrid crate](https://crates.io/crates/vello_hybrid/0.2.0) is available under Apache-2.0 or MIT.
- [Kurbo contributors](https://github.com/linebender/kurbo/graphs/contributors) provide the curve and geometry primitives. [Peniko contributors](https://github.com/linebender/peniko/graphs/contributors) provide paint and styling types.
- [wgpu contributors](https://github.com/gfx-rs/wgpu/graphs/contributors) maintain the graphics abstraction. [Rayon contributors](https://github.com/rayon-rs/rayon/graphs/contributors) provide the parallel worker infrastructure.

This project is independently maintained and has no upstream endorsement. Each dependency retains its own license. Development and testing used AI assistance.

### Retained viewport (wgpu 30)

Use `viewport::Viewport` for one immutable scene on one device. Call `render` with the physical size and camera, sample the returned texture on the same queue and treat it as read-only. The renderer owns two output slots. A slot may be overwritten two submissions later. Keep the slot and texture identity together when registering textures with a compositor. A resize replaces the targets but keeps bitmap levels.

The viewport checks exact cameras before using tile and anchor caches. Use `invalidate_region` for the union of old and new vector bounds. Use `invalidate` when replacing a bitmap or changing scene-wide settings. The optional `idle_step` prepares pan coverage and can release speculative data under memory pressure. Use `ImagePyramid` for one source with a fixed filter chain, and `LayerCache` for host snapshots with separate identities. The host supplies the scene, input, pixel decoding, available memory and presentation.
