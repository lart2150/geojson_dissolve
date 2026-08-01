# GeoJSON Desolve Rust

This simple application dissolves (unions) one or more GeoJSON files into a single geometry. I created this because I was trying to combine very large GeoJSON files that took @turf/union longer then I wanted to find the union of.  This application for my usecase is over 200 times faster and 8 times less ram compared to @turf/union.


- Accepts multiple input files and glob patterns (data/*.geojson, data/**/*.json).
- Merges every polygon in one pass with `i_overlay`, streaming inputs and outputs so peak RAM stays close to the size of the geometry itself.
- Outputs a single `FeatureCollection` containing one `Feature`: the dissolved geometry (a `Polygon` or `MultiPolygon`).
- Saves a brotli compressed copy of the geojson

### A note on the boolean-op engine

The union calls `i_overlay` directly instead of going through `geo::algorithm::unary_union`. `geo` is a thin wrapper over the same engine, but it pins older versions that cannot process real scan data: geo 0.32 (i_overlay 4.0.x) aborts on a 173 MB layer with a single ~204 GiB allocation request, and geo 0.33 (i_overlay 4.5.x) runs for 15+ minutes on a 316 MB layer without finishing. i_overlay 7 dissolves both in seconds.

Two practical consequences:

- **Don't downgrade `i_overlay`,** and don't reintroduce a `geo` dependency for the union.
- **Union everything in one call.** Pre-merging subsets (per-file or batched) to "save memory" makes things *worse*: the engine's cost isn't linear in polygon count, and small subsets hit pathological cases far more often than the whole set does. One tile on its own can still hang the engine while all 221 tiles of its layer dissolve in seconds.


## Build
`cargo build --release`

The binary will be at:
`target/release/geojson_dissolve`

## Usage

### Basic dissolve
```
target/release/geojson_dissolve \
  path/to/input.geojson \
  --out path/to/dissolved.geojson
```
This writes:
* path/to/dissolved.geojson
* path/to/dissolved.geojson.br (Brotli‑compressed copy)

### Multiple files
```
target/release/geojson_dissolve \
  data/a.geojson data/b.geojson data/c.geojson \
  --out out/dissolved.geojson
```
All polygonal geometries found across the listed files are dissolved together.

### Glob patterns
```
target/release/geojson_dissolve \
  "data/*.geojson" \
  --out out/dissolved.geojson
```

### You can mix literal paths and globs:
```
target/release/geojson_dissolve \
  "data/*.geojson" more/specific.geojson "other/**/*.json" \
  --out out/dissolved.geojson
```

### Brotli options
You can tune compression:
* --br-quality <0..11>: higher = smaller file (slower). Default: 8
* --br-lgwin <10..24>: sliding window (log2). Larger windows can compress large files better. Default: 22
```
target/release/geojson_dissolve \
  "data/*.geojson" \
  --out out/dissolved.geojson \
  --br-quality 11 \
  --br-lgwin 24
```
