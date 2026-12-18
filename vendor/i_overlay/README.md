# i_overlay 9.0.1 for TraceDraw

This is a modified copy of [iOverlay](https://github.com/iShape-Rust/iOverlay/tree/7a9e659a0355af272cb26383be169557a78e5ea4/iOverlay)
by Nail Sharipov and the upstream contributors. The published crate checksum
is `1bc8ccb58877c937614dbff9e59b9e87f49d3c45167f5c39c21fc3d9945a6c16`.

The local fork adjusts intersection rounding and solver selection. It groups
fragments locally, chooses search direction, reuses grid buffers, and uses
checked u128 arithmetic for suitable intersections. Perpendicular axis-aligned
segments can use their known x and y coordinates directly.

The workspace uses this library for polygon operations in the document core.
The [tests](tests/) and [geometry audit](audit/main.rs) accompany the fork.
Generated measurements are excluded. Both [MIT](LICENSE-MIT) and
[Apache-2.0](LICENSE-APACHE) license texts are included.
