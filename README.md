# earcut (Rust)

[![CI](https://github.com/georust/earcut/actions/workflows/ci.yml/badge.svg)](https://github.com/georust/earcut/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/georust/earcut/graph/badge.svg)](https://codecov.io/gh/georust/earcut)
[![Crates.io Version](https://img.shields.io/crates/v/earcut)](https://crates.io/crates/earcut)

A Rust port of the [mapbox/earcut](https://github.com/mapbox/earcut) polygon triangulation library.

- Tracks [mapbox/earcut 3.3.0](https://github.com/mapbox/earcut/releases/tag/v3.3.0), including optional Delaunay refinement.
- Designed to avoid unnecessary memory allocations. Internal buffers and the output index vector can be reused across multiple triangulations.
- Also provides `earcut::int::EarcutI32` for integer coordinates with exact integer predicates.
- An additional helper, `utils3d::project3d_to_2d`, projects coplanar 3D polygons onto a 2D plane for use with earcut.

<p align="center">
<img src="./docs/image.png" width="300">
</p>


## Benchmarks

Time per iteration (smaller is better). Measured on a MacBook Pro (M4 Pro).

| Polygon | earcut.hpp (C++) | earcut (Rust f64) | earcut (Rust i32) |
|---------|-----------------:|------------------:|------------------:|
| bad_hole | 1.50 µs | 993 ns | 1.13 µs |
| building | 195 ns | 88.6 ns | 115 ns |
| degenerate | 93.3 ns | 26.7 ns | 33.0 ns |
| dude | 2.97 µs | 3.23 µs | (float coords) |
| empty_square | 191 ns | 46.3 ns | 48.8 ns |
| water | 135 µs | 112 µs | 99.7 µs |
| water2 | 112 µs | 77.2 µs | 76.4 µs |
| water3 | 8.51 µs | 8.19 µs | 7.78 µs |
| water3b | 860 ns | 549 ns | 607 ns |
| water4 | 33.9 µs | 31.7 µs | 29.1 µs |
| water_huge | 785 µs | 526 µs | 412 µs |
| water_huge2 | 1.67 ms | 954 µs | 839 µs |
| water_huge3 | 17.0 ms | 4.47 ms | 4.21 ms |
| MVT corpus | 198 ms | 141 ms | 128 ms |

Both implementations use their public APIs. Rust reuses buffers and C++ allocates per call.

## Demo

A simple egui-based visualizer for inspecting how earcut works.

```bash
cargo run --example visualizer
```

<p align="center">
<img src="./docs/visualizer.png" width="auto">
</p>

## License

Licensed under either the MIT License ([LICENSE-MIT](./LICENSE-MIT)) or the Apache License 2.0 ([LICENSE-APACHE](./LICENSE-APACHE)) at your option.

This project contains portions derived from [mapbox/earcut](https://github.com/mapbox/earcut), originally distributed under the ISC License ([LICENSE-ISC](./LICENSE-ISC)).
