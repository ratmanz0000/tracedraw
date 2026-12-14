# PNG Extreme 0.18.1E6

[Source and tests](https://github.com/ratmanz0000/png-extreme/tree/b55931cf6e2c809bee3d285504e6f9ffd8d39e76)
from ratmanz0000/png-extreme, tag v0.18.1E6. Based on
[image-rs/image-png](https://github.com/image-rs/image-png/tree/2a3f980245e3ae38b82ade96533e7b450e8477bb).
[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE).

TraceDraw: the library sources are unchanged. This snapshot omits the
standalone test suite, benchmarks, examples and development dependencies.
The Cargo package stays png 0.18.1 for compatibility with image.
The standard decoder borrows unconverted rows. Streaming previews and crops require explicit calls.

Includes a modified [fdeflate 0.3.7](vendor/fdeflate/README.md) under MIT OR Apache-2.0.
