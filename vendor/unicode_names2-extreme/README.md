# unicode_names2

## TraceDraw integration

The library and its build-time generator come from the crates.io releases
of [unicode_names2](https://crates.io/crates/unicode_names2/4.0.0) and
[unicode_names2_generator](https://crates.io/crates/unicode_names2_generator/4.0.0)
at upstream commit `1c604df23a776e3ef91b640d299671319afa1a83`. Both use
the original Unicode 17.0 data in `data/`. See `data/LICENSE-UNICODE`,
`LICENSE-MIT` and `LICENSE-APACHE`.

The local generator uses a seeded rand 0.10 RNG to construct tables and
emits byte-string aliases for the phf 0.14 macro. This keeps both directions
of the public API without a second phf_codegen dependency. Optional timing
uses std::time. To run the exhaustive table and alias tests on stable Rust,
run `cargo test --workspace --lib` from this directory. The upstream nightly
benchmarks remain available with the `unstable` feature.

## Library

Time and memory efficiently mapping characters to and from their
Unicode 17.0 names, at runtime and compile-time.

```rust
fn main() {
    println!("☃ is called {}", unicode_names2::name('☃')); // SNOWMAN
    println!("{} is happy", unicode_names2::character("white smiling face")); // ☺
    // (NB. case insensitivity)
}
```

The maps are compressed using similar tricks to Python's `unicodedata`
module, although those here are about 70KB (12%) smaller.

[**Documentation**](https://docs.rs/unicode_names2)
