# TIFF Extreme 0.11.3E

[Source and tests](https://github.com/ratmanz0000/tiff-extreme/tree/7c80f917f2a6eee8f2b30a1f00a375fb19c68e26)
from ratmanz0000/tiff-extreme, tag v0.11.3E. Based on
[image-rs/image-tiff](https://github.com/image-rs/image-tiff/tree/e41159ce058bf193718b017599e2d7d53e9ccc92).
MIT, see [LICENSE](LICENSE).

TraceDraw: the library sources are unchanged. This snapshot omits the
standalone test suite, benchmarks, examples and development dependencies.
The Cargo package stays tiff 0.11.3 for compatibility with image.
The standard decoder uses the packed-sample and strip optimizations.
Parallel, viewport and pyramid decoding require explicit calls.
