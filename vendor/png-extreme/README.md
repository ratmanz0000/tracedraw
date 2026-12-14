# PNG Extreme 0.18.1E4

[Source and tests](https://github.com/ratmanz0000/png-extreme/tree/706a41b08d2606c0ebcee4970372b4392c036683)
from ratmanz0000/png-extreme, tag v0.18.1E4. Based on
[image-rs/image-png](https://github.com/image-rs/image-png/tree/2a3f980245e3ae38b82ade96533e7b450e8477bb).
[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE).

TraceDraw: the library sources are unchanged. This snapshot omits the
standalone test suite, benchmarks, examples and development dependencies.
The Cargo package stays png 0.18.1 for compatibility with image.
The standard decoder borrows unconverted rows. Streaming previews and crops require explicit calls.

Includes a modified [fdeflate 0.3.7](vendor/fdeflate/README.md) under MIT OR Apache-2.0.
