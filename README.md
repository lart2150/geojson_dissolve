# GeoJSON Desolve Rust

This simple application uses geo::algorithm::unary_union to desolve or create the union of one or more GeoJSON files. I created this because I was trying to combine very large GeoJSON files that took @turf/union longer then I wanted to find the union of.  This application for my usecase is over 200 times faster and 8 times less ram compared to @turf/union.


- Accepts multiple input files and glob patterns (data/*.geojson, data/**/*.json).
- Uses `geo`’s efficient `unary_union` to merge many polygons in one pass.
- Outputs a single `FeatureCollection` containing one `Feature`: the dissolved geometry (a `Polygon` or `MultiPolygon`).
- Saves a brotli compressed copy of the geojson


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
