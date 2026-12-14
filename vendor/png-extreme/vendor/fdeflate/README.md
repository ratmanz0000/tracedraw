# PNG Extreme DEFLATE snapshot

Based on [fdeflate 0.3.7](https://github.com/image-rs/fdeflate/tree/c365c7e6ffa81feb2e1fb762eed7299f05c9b0ca).
Modified src/decompress.rs to expand repeated matches by doubling, specialize
four-byte runs, and retain fixed-width short copies. E4 also changes Huffman
lookup scheduling, reuses shifted bits, and verifies a predicted bit offset
before consuming any speculative result. Includes boundary tests.
E5 uses two 64-bit sample masks and one speculative lookup at bit 16.
The prediction requires a verified boundary. Partial output windows now
include queued runs in the Adler-32 checksum before returning.
The test-only miniz_oxide dependency is updated to 0.8.9.
Original licenses apply. Upstream README follows.

# fdeflate

[![crates.io](https://img.shields.io/crates/v/fdeflate.svg)](https://crates.io/crates/fdeflate)
[![Documentation](https://docs.rs/fdeflate/badge.svg)](https://docs.rs/fdeflate)
[![Build Status](https://img.shields.io/github/actions/workflow/status/image-rs/fdeflate/rust.yml?label=Rust%20CI)](https://github.com/image-rs/fdeflate/actions)

A fast and safe deflate implementation for PNG.

This crate contains an optimized implementation of the [deflate algorithm](https://en.wikipedia.org/wiki/Deflate) tuned for PNG images.

At least on PNG data, our decoder rivals the performance of `zlib-ng` and `zlib-rs` without using any `unsafe` code.

When compressing it makes a bunch of simplifying assumptions that
drastically improve encoding speed while still being compatible with zlib:

- Exactly one block per deflate stream.
- No distance codes except for run length encoding of zeros.
- A single fixed huffman tree trained on a large corpus of PNG images.
- All huffman codes are <= 12 bits.

### Inspiration

The algorithms in this crate take inspiration from multiple sources:
* [fpnge](https://github.com/veluca93/fpnge)
* [zune-inflate](https://github.com/etemesi254/zune-image/tree/main/zune-inflate)
* [RealTime Data Compression blog](https://fastcompression.blogspot.com/2015/10/huffman-revisited-part-4-multi-bytes.html)
