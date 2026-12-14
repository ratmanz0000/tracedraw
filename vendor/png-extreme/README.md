# PNG Extreme 0.18.1E2

[Source and tests](https://github.com/ratmanz0000/png-extreme/tree/b514136f977db8787157f8f26e57114c5e99ac8b)
from ratmanz0000/png-extreme, tag v0.18.1E2. Based on
[image-rs/image-png](https://github.com/image-rs/image-png/tree/2a3f980245e3ae38b82ade96533e7b450e8477bb).
[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE).

TraceDraw: the library sources are unchanged. This snapshot omits the
standalone test suite, benchmarks, examples and development dependencies.
The Cargo package stays png 0.18.1 for compatibility with image.
The standard decoder borrows unconverted rows. Streaming previews and crops require explicit calls.
