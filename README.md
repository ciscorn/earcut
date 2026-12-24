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
| bad_hole | 1.50 µs | 1.01 µs | 1.18 µs |
| building | 192 ns | 86.9 ns | 120 ns |
| degenerate | 92.1 ns | 26.0 ns | 32.1 ns |
| dude | 2.91 µs | 3.23 µs | — |
| empty_square | 176 ns | 46.3 ns | 48.5 ns |
| water | 131 µs | 110 µs | 119 µs |
| water2 | 106 µs | 75.2 µs | 89.2 µs |
| water3 | 8.29 µs | 7.60 µs | 8.61 µs |
| water3b | 856 ns | 547 ns | 646 ns |
| water4 | 33.6 µs | 30.1 µs | 33.8 µs |
| water_huge | 753 µs | 537 µs | 562 µs |
| water_huge2 | 1.62 ms | 977 µs | 965 µs |
| water_huge3 | 16.7 ms | 4.63 ms | 4.49 ms |
| MVT corpus | 195 ms | 142 ms | 132 ms |

Public APIs: Rust reuses buffers; C++ allocates per call. `dude` uses non-integer coordinates and is excluded from `EarcutI32`.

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
