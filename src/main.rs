
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::Parser;

use geo_types::{Coord, Geometry, LineString, MultiPolygon, Polygon};
use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::float::overlay::{FloatOverlay, OverlayOptions};

use geojson::{GeoJson, Geometry as GjGeometry};
use glob::glob;
use mimalloc::MiMalloc;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::ser::{CompactFormatter, Formatter};

// Swap in mimalloc as the global allocator. Windows' system allocator
// fragments aggressively and rarely returns freed memory to the OS, which
// inflates RSS during a heavy combine. mimalloc reclaims more aggressively
// and typically cuts observed RSS on allocation-heavy workloads. No effect
// on output bytes.
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// Dissolve (union) polygonal geometries from one or more GeoJSON files
/// (supporting glob patterns like `data/*.geojson`), write to an output
/// .geojson file, and also write a Brotli-compressed copy with `.br` appended.
#[derive(Parser, Debug)]
#[command(author, version, about)]
struct Args {
    /// Input GeoJSON file(s) or glob patterns
    /// Examples:
    ///   data/a.geojson data/b.geojson
    ///   data/*.geojson
    ///   data/**/*.geojson
    #[arg(required = true)]
    inputs: Vec<String>,

    /// Output GeoJSON filename (required). A .br file will also be written.
    #[arg(short, long)]
    out: PathBuf,

    /// Brotli compression quality (0–11, higher is smaller/slower; default 8)
    #[arg(long, default_value_t = 8)]
    br_quality: u32,

    /// Brotli window size as log2 (10–24). Larger windows can compress better on big files; default 22
    #[arg(long, default_value_t = 22)]
    br_lgwin: u32,

    /// Print stage timing + polygon counts to stderr so you can see where
    /// the pipeline is spending time / memory. No effect on output files.
    #[arg(short, long)]
    verbose: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let v = args.verbose;
    let t0 = Instant::now();
    log_stage(v, t0, "start");

    // Expand any glob patterns and collect all files
    let input_files = expand_inputs(&args.inputs)?;
    if input_files.is_empty() {
        bail!("No input files matched the provided paths/patterns.");
    }
    log_stage(
        v,
        t0,
        &format!("expanded {} input file(s)", input_files.len()),
    );

    // Collect polygons from ALL input files into one pool, then dissolve the
    // whole pool in a single `dissolve` call.
    //
    // Do NOT be tempted to "help" the union by pre-merging subsets (per-file
    // unions, spatially-sorted batches, and so on). It is slower and it is
    // dangerous: the boolean-op engine has input-dependent pathological cases,
    // and feeding it small subsets hits them far more often than one big call
    // does. On this project's tile data, unioning a single 1.2 MB tile
    // (1804 polygons, 32k vertices) on its own still loops forever, while all
    // 221 tiles of that layer at once — 196,606 polygons, 4.15M vertices —
    // dissolve in a couple of seconds inside 0.2 GB. See the
    // `dissolves_whole_layer_promptly` regression test.
    let mut all_polys: Vec<Polygon<f64>> = Vec::new();

    for (idx, path) in input_files.iter().enumerate() {
        ingest_polygons(path, &mut all_polys)
            .with_context(|| format!("Failed to process input: {}", path.display()))?;

        if v && (idx + 1) % 25 == 0 {
            eprintln!(
                "[verbose t+{:7.1}s]   ingested {}/{} files ({} polys accumulated)",
                t0.elapsed().as_secs_f64(),
                idx + 1,
                input_files.len(),
                all_polys.len(),
            );
        }
    }

    if all_polys.is_empty() {
        bail!("No Polygon/MultiPolygon geometries found in any input file.");
    }
    log_stage(
        v,
        t0,
        &format!("all inputs read ({} polys)", all_polys.len()),
    );

    // Dissolve. One call, full-precision input — see the note above.
    let mut dissolved: MultiPolygon<f64> = dissolve(&all_polys);
    drop(all_polys);
    log_stage(
        v,
        t0,
        &format!("union done ({} output polys)", dissolved.0.len()),
    );

    // Round output coordinates to 6 decimal places (~11 cm) after the union.
    // Affects only the textual precision of the serialized output, not the
    // geometric merging (which has already happened).
    round_multipolygon_in_place(&mut dissolved);
    log_stage(v, t0, "rounded to 6 decimals");

    // Stream the FeatureCollection JSON directly from the `MultiPolygon`
    // to both the plain `.geojson` and the Brotli-compressed `.br` file. This
    // skips the `geojson::Value` clone (which would otherwise materialize a
    // parallel `Vec<Vec<Vec<Vec<f64>>>>` copy of every coordinate) along with
    // the `Feature` / `FeatureCollection` wrapper structs.
    let br_path = append_br(&args.out);
    log_stage(v, t0, "writing outputs");
    write_outputs(&dissolved, &args.out, &br_path, args.br_quality, args.br_lgwin)?;
    drop(dissolved);
    log_stage(v, t0, "outputs written");

    eprintln!("Processed {} file(s).", input_files.len());
    for p in &input_files {
        eprintln!("  - {}", p.display());
    }
    eprintln!("Wrote:");
    eprintln!("  {}", args.out.display());
    eprintln!("  {}", br_path.display());

    if v {
        eprintln!("[verbose] total elapsed {:.1}s", t0.elapsed().as_secs_f64());
    }

    Ok(())
}

/// Emit a single timing/progress line on stderr when `enabled`.
fn log_stage(enabled: bool, t0: Instant, msg: &str) {
    if enabled {
        eprintln!("[verbose t+{:7.1}s] {}", t0.elapsed().as_secs_f64(), msg);
    }
}

/// Expand a list of input strings into concrete file paths.
/// Each item can be a literal path or a glob pattern.
fn expand_inputs(inputs: &[String]) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();

    for item in inputs {
        if has_glob_chars(item) {
            // Expand glob pattern
            for entry in glob(item)
                .with_context(|| format!("Invalid glob pattern: {item}"))?
            {
                match entry {
                    Ok(path) if path.is_file() => files.push(path),
                    Ok(path) if path.is_dir() => {
                        // If a directory matched, you can choose to skip or recurse.
                        // For now, skip directories.
                        eprintln!("Skipping directory matched by glob: {}", path.display());
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("Glob error for pattern '{}': {}", item, e),
                }
            }
        } else {
            // Treat as a literal path
            let p = Path::new(item).to_path_buf();
            if p.is_file() {
                files.push(p);
            } else {
                eprintln!("Skipping non-file path: {}", p.display());
            }
        }
    }

    Ok(files)
}

/// Detect if a string contains glob metacharacters.
fn has_glob_chars(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

/// Stream-extract polygons from a GeoJSON file into `out`.
///
/// FeatureCollections are parsed feature-by-feature via `FeatureReader`, so
/// the fully-parsed JSON tree never has to live in RAM alongside the
/// extracted polygons. Bare Feature / Geometry inputs fall back to a
/// whole-file parse (these are typically tiny).
fn ingest_polygons(path: &Path, out: &mut Vec<Polygon<f64>>) -> Result<()> {
    let file = fs::File::open(path)
        .with_context(|| format!("Failed to open input: {}", path.display()))?;
    let mut reader = BufReader::new(file);

    // Peek at the start of the file (no consume) to detect the top-level
    // GeoJSON type. FeatureCollections always carry the literal
    // `"FeatureCollection"` near the start; otherwise fall back to a full
    // parse via the `GeoJson` enum.
    let is_feature_collection = {
        let head = reader.fill_buf().context("Failed to read input header")?;
        String::from_utf8_lossy(head).contains("\"FeatureCollection\"")
    };

    if is_feature_collection {
        // Stream features with a custom-deserialized geometry field that
        // walks JSON tokens straight into `geo_types::Polygon` /
        // `MultiPolygon`, bypassing the `geojson::Value` /
        // `Vec<Vec<Vec<Vec<f64>>>>` intermediate that the default
        // `geojson::Feature::deserialize` builds per feature. On a file
        // containing a single huge MultiPolygon Feature, that intermediate
        // is the difference between ~250 MB and ~2.8 GB of transient RAM.
        //
        // `FeatureIterator` is `#[doc(hidden)]` and `#[deprecated]` in the
        // geojson crate but it's the only public entry point that lets us
        // parameterize the per-feature output type — the supported
        // `FeatureReader::deserialize::<T>()` API still routes everything
        // through a buffered `serde_json::Value` first.
        #[allow(deprecated)]
        let iter = geojson::FeatureIterator::<_, StreamFeature>::new(reader);
        for feat in iter {
            let feat = feat.context("Failed to read feature from FeatureCollection")?;
            // Polygons go into the pool at full input precision. Rounding
            // happens once, after the union — snapping coordinates before a
            // boolean op perturbs vertices for no benefit here (adjacent
            // tiles already share bit-identical boundary coordinates) and
            // only gives the engine more chances to misbehave.
            match feat.geometry {
                Some(RawGeom::Polygon(p)) => out.push(p),
                Some(RawGeom::MultiPolygon(mp)) => out.extend(mp.0),
                Some(RawGeom::Other) | None => {
                    // Ignore Points / LineStrings / null geometries.
                }
            }
        }
    } else {
        let mut text = String::new();
        reader
            .read_to_string(&mut text)
            .with_context(|| format!("Failed to read input: {}", path.display()))?;
        let gj: GeoJson = text
            .parse()
            .with_context(|| format!("Failed to parse input as GeoJSON: {}", path.display()))?;
        drop(text);

        match gj {
            GeoJson::Geometry(geom) => push_geometry(out, geom)?,
            GeoJson::Feature(feat) => {
                if let Some(geom) = feat.geometry {
                    push_geometry(out, geom)?;
                }
            }
            GeoJson::FeatureCollection(fc) => {
                for mut feat in fc.features {
                    if let Some(geom) = feat.geometry.take() {
                        push_geometry(out, geom)?;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Convert a GeoJSON geometry to `geo::Geometry<f64>` and push any polygonal
/// parts into the vector at full input precision. Consumes `geom` — no clone.
fn push_geometry(polys: &mut Vec<Polygon<f64>>, geom: GjGeometry) -> Result<()> {
    let g: Geometry<f64> = Geometry::try_from(geom)
        .context("Failed converting GeoJSON geometry to geo::Geometry")?;

    match g {
        Geometry::Polygon(p) => polys.push(p),
        Geometry::MultiPolygon(mp) => polys.extend(mp.0),
        _ => {
            // ignore non-polygonal geometries
        }
    }

    Ok(())
}

/// Return a new path with `.br` appended to the filename (after existing extension).
fn append_br(out: &PathBuf) -> PathBuf {
    let mut s = out.to_string_lossy().into_owned();
    s.push_str(".br");
    PathBuf::from(s)
}

/// Serialize the dissolved MultiPolygon as a one-Feature FeatureCollection,
/// fanning the bytes out to both the plain `.geojson` file and the
/// Brotli-compressed `.geojson.br` file via a tee writer. Bytes are emitted
/// directly from the `geo::MultiPolygon` — no `geojson::Value` intermediate.
fn write_outputs(
    mp: &MultiPolygon<f64>,
    out_path: &PathBuf,
    br_path: &PathBuf,
    br_quality: u32,
    br_lgwin: u32,
) -> Result<()> {
    let plain_file = fs::File::create(out_path)
        .with_context(|| format!("Failed to create {}", out_path.display()))?;
    let plain_writer = BufWriter::with_capacity(64 * 1024, plain_file);

    let br_file = fs::File::create(br_path)
        .with_context(|| format!("Failed to create {}", br_path.display()))?;
    let br_buf = BufWriter::with_capacity(64 * 1024, br_file);
    let q = br_quality.min(11);
    let w = br_lgwin.clamp(10, 24);
    // Brotli's per-call overhead dominates on small writes; use a large
    // internal buffer so each compression batch is substantial.
    let br_writer = brotli::CompressorWriter::new(br_buf, 64 * 1024, q, w);

    // The direct serializer emits many tiny `write` calls (one per `[`, `,`,
    // f64 token, etc.). Coalesce them into 64 KB chunks before broadcasting
    // to the two downstream writers — otherwise every tiny write traverses
    // both branches and the brotli state machine.
    let tee = TeeWriter::new(plain_writer, br_writer);
    let mut buffered_tee = BufWriter::with_capacity(64 * 1024, tee);
    write_dissolved_feature_collection(&mut buffered_tee, mp)
        .context("Failed to serialize output GeoJSON")?;
    buffered_tee
        .flush()
        .context("Failed to flush output writers")?;
    // Dropping `buffered_tee` finalizes the Brotli stream and flushes the BufWriters.

    Ok(())
}

/// Emit the GeoJSON FeatureCollection JSON for a single MultiPolygon feature,
/// byte-for-byte equivalent to:
///     serde_json::to_writer(w, &FeatureCollection {
///         features: vec![Feature { geometry: Some(Geometry::from(mp)), .. }],
///         bbox: None, foreign_members: None
///     })
/// but without building any of those wrapper structs or the `geojson::Value`
/// `Vec<Vec<Vec<Vec<f64>>>>` clone of the coordinates. Field order matches
/// what the geojson crate's `Serialize` impls produce (`type` before
/// `features`/`geometry`; `geometry` before `properties`; etc.).
fn write_dissolved_feature_collection<W: Write>(
    w: &mut W,
    mp: &MultiPolygon<f64>,
) -> io::Result<()> {
    let mut fmt = CompactFormatter;
    w.write_all(
        br#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"MultiPolygon","coordinates":["#,
    )?;
    for (i, poly) in mp.0.iter().enumerate() {
        if i > 0 {
            w.write_all(b",")?;
        }
        write_polygon_coords(w, &mut fmt, poly)?;
    }
    w.write_all(br#"]},"properties":null}]}"#)?;
    Ok(())
}

fn write_polygon_coords<W: Write>(
    w: &mut W,
    fmt: &mut CompactFormatter,
    p: &Polygon<f64>,
) -> io::Result<()> {
    w.write_all(b"[")?;
    write_ring(w, fmt, p.exterior())?;
    for interior in p.interiors() {
        w.write_all(b",")?;
        write_ring(w, fmt, interior)?;
    }
    w.write_all(b"]")?;
    Ok(())
}

fn write_ring<W: Write>(
    w: &mut W,
    fmt: &mut CompactFormatter,
    ls: &LineString<f64>,
) -> io::Result<()> {
    w.write_all(b"[")?;
    for (i, c) in ls.0.iter().enumerate() {
        if i > 0 {
            w.write_all(b",")?;
        }
        w.write_all(b"[")?;
        fmt.write_f64(w, c.x)?;
        w.write_all(b",")?;
        fmt.write_f64(w, c.y)?;
        w.write_all(b"]")?;
    }
    w.write_all(b"]")?;
    Ok(())
}

/// Writer that forwards every byte to two underlying writers.
struct TeeWriter<A, B> {
    a: A,
    b: B,
}

impl<A: Write, B: Write> TeeWriter<A, B> {
    fn new(a: A, b: B) -> Self {
        Self { a, b }
    }
}

impl<A: Write, B: Write> Write for TeeWriter<A, B> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.a.write_all(buf)?;
        self.b.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.a.flush()?;
        self.b.flush()?;
        Ok(())
    }
}

/// Dissolve every polygon in `polys` into a single `MultiPolygon`.
///
/// This is `geo::algorithm::unary_union` reimplemented against a current
/// i_overlay: flatten every ring of every polygon into one flat list of
/// subject contours, then overlay with `Subject` / `Positive` so that
/// counter-clockwise exteriors fill and clockwise holes punch out. It matches
/// what geo 0.33.1 does in `src/algorithm/bool_ops/mod.rs`, minus geo's
/// pinned-and-broken engine version — see the note in Cargo.toml.
///
/// One call for the whole input. Do not pre-merge subsets to "help" it: the
/// engine's cost is not linear in the polygon count and small subsets are
/// likelier to land on a pathological case than the full set is.
fn dissolve(polys: &[Polygon<f64>]) -> MultiPolygon<f64> {
    let mut subject: Vec<Vec<[f64; 2]>> = Vec::new();
    for p in polys {
        push_contour(&mut subject, p.exterior(), true);
        for hole in p.interiors() {
            push_contour(&mut subject, hole, false);
        }
    }

    let shapes = FloatOverlay::with_subj_custom(
        &subject,
        OverlayOptions::<f64>::ogc(),
        Default::default(),
    )
    .overlay(OverlayRule::Subject, FillRule::Positive);
    drop(subject);

    MultiPolygon(shapes.into_iter().map(polygon_from_shape).collect())
}

/// Append `ring` to `subject` as an i_overlay contour.
///
/// Two conversions happen here: i_overlay contours are *implicitly* closed, so
/// the duplicated final coordinate GeoJSON/geo rings carry is dropped; and the
/// winding is normalized for the `Positive` fill rule — exteriors
/// counter-clockwise, holes clockwise — regardless of how the input was wound.
fn push_contour(subject: &mut Vec<Vec<[f64; 2]>>, ring: &LineString<f64>, exterior: bool) {
    // A closed ring needs 4 coordinates to bound any area; anything shorter
    // contributes nothing to the union.
    if ring.0.len() < 4 {
        return;
    }
    let mut contour: Vec<[f64; 2]> = ring.0[..ring.0.len() - 1]
        .iter()
        .map(|c| [c.x, c.y])
        .collect();
    if (signed_area(&contour) > 0.0) != exterior {
        contour.reverse();
    }
    subject.push(contour);
}

/// Twice-the-signed-area / 2 (the shoelace formula) for an implicitly closed
/// contour. Positive means counter-clockwise.
fn signed_area(ring: &[[f64; 2]]) -> f64 {
    let n = ring.len();
    let mut acc = 0.0;
    for i in 0..n {
        let j = if i + 1 == n { 0 } else { i + 1 };
        acc += ring[i][0] * ring[j][1] - ring[j][0] * ring[i][1];
    }
    acc * 0.5
}

/// Convert one i_overlay output shape (exterior contour first, then holes)
/// back into a `Polygon`, re-closing each ring the way geo-types expects.
fn polygon_from_shape(shape: Vec<Vec<[f64; 2]>>) -> Polygon<f64> {
    let mut rings = shape.into_iter().map(|path| {
        let mut ls = LineString(
            path.into_iter()
                .map(|[x, y]| Coord { x, y })
                .collect::<Vec<_>>(),
        );
        ls.close();
        ls
    });
    let exterior = rings.next().unwrap_or_else(|| LineString(Vec::new()));
    Polygon::new(exterior, rings.collect())
}

/// Round a scalar to 6 decimal places. Uses round-to-nearest (not truncation)
/// to avoid a downward bias on negative values.
fn round6(x: f64) -> f64 {
    (x * 1_000_000.0).round() / 1_000_000.0
}

fn round_linestring_in_place(ls: &mut LineString<f64>) {
    for c in ls.0.iter_mut() {
        c.x = round6(c.x);
        c.y = round6(c.y);
    }
}

fn round_polygon_in_place(p: &mut Polygon<f64>) {
    p.exterior_mut(|ls: &mut LineString<f64>| round_linestring_in_place(ls));
    p.interiors_mut(|interiors: &mut [LineString<f64>]| {
        for ls in interiors.iter_mut() {
            round_linestring_in_place(ls);
        }
    });
}

fn round_multipolygon_in_place(mp: &mut MultiPolygon<f64>) {
    for p in mp.0.iter_mut() {
        round_polygon_in_place(p);
    }
}

// ---------------------------------------------------------------------------
// Streaming feature deserialization directly into `geo_types`.
//
// The default `geojson::Feature` deserialize impl buffers each feature into a
// `serde_json::Map<String, serde_json::Value>` before producing a `Feature`,
// and `Feature.geometry` is itself a `geojson::Geometry` holding a
// `Vec<Vec<Vec<Vec<f64>>>>` per MultiPolygon. For a file containing a single
// huge MultiPolygon feature (the pathology that produced a 2.8 GB ingest
// peak on one observed dataset), that nested-`Vec` intermediate dwarfs the
// final `geo_types` form.
//
// `StreamFeature` plus the `RawGeom` deserializer below walk JSON tokens
// directly into `geo_types::Polygon` / `MultiPolygon`, so the only thing
// alive after a feature is parsed is the packed `Vec<Coord<f64>>` we
// actually want.

#[derive(Deserialize)]
struct StreamFeature {
    #[serde(default)]
    geometry: Option<RawGeom>,
}

enum RawGeom {
    Polygon(Polygon<f64>),
    MultiPolygon(MultiPolygon<f64>),
    /// Anything else (Point, LineString, GeometryCollection, …) — ingested
    /// as a no-op so non-polygonal features are silently dropped, matching
    /// the original `Geometry::try_from(...) => _ => {}` arm.
    Other,
}

impl<'de> Deserialize<'de> for RawGeom {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_map(RawGeomVisitor)
    }
}

#[derive(Clone, Copy)]
enum GeomKind {
    Polygon,
    MultiPolygon,
    Other,
}

struct RawGeomVisitor;

impl<'de> Visitor<'de> for RawGeomVisitor {
    type Value = RawGeom;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "a GeoJSON Geometry object")
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut kind: Option<GeomKind> = None;
        let mut result: RawGeom = RawGeom::Other;
        // Fallback buffer for the rare "coordinates before type" case. The
        // geojson crate's serializer always emits `type` first so the
        // common path never touches this.
        let mut deferred_coords: Option<serde_json::Value> = None;

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "type" => {
                    let t: String = map.next_value()?;
                    let k = match t.as_str() {
                        "Polygon" => GeomKind::Polygon,
                        "MultiPolygon" => GeomKind::MultiPolygon,
                        _ => GeomKind::Other,
                    };
                    kind = Some(k);
                    if let Some(v) = deferred_coords.take() {
                        result = geom_from_value(k, v).map_err(de::Error::custom)?;
                    }
                }
                "coordinates" => match kind {
                    Some(GeomKind::Polygon) => {
                        let p = map.next_value_seed(PolygonCoordsSeed)?;
                        result = RawGeom::Polygon(p);
                    }
                    Some(GeomKind::MultiPolygon) => {
                        let mp = map.next_value_seed(MultiPolygonCoordsSeed)?;
                        result = RawGeom::MultiPolygon(mp);
                    }
                    Some(GeomKind::Other) => {
                        let _: de::IgnoredAny = map.next_value()?;
                    }
                    None => {
                        // type hasn't been seen yet — buffer this object.
                        deferred_coords = Some(map.next_value()?);
                    }
                },
                _ => {
                    let _: de::IgnoredAny = map.next_value()?;
                }
            }
        }

        Ok(result)
    }
}

// ---- streaming seeds (the type-first fast path) --------------------------

struct PolygonCoordsSeed;

impl<'de> DeserializeSeed<'de> for PolygonCoordsSeed {
    type Value = Polygon<f64>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        d: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_seq(PolygonCoordsVisitor)
    }
}

struct PolygonCoordsVisitor;

impl<'de> Visitor<'de> for PolygonCoordsVisitor {
    type Value = Polygon<f64>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "an array of GeoJSON Polygon rings")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let exterior = seq
            .next_element_seed(RingSeed)?
            .unwrap_or_else(|| LineString::new(Vec::new()));
        let mut interiors = Vec::new();
        while let Some(r) = seq.next_element_seed(RingSeed)? {
            interiors.push(r);
        }
        Ok(Polygon::new(exterior, interiors))
    }
}

struct MultiPolygonCoordsSeed;

impl<'de> DeserializeSeed<'de> for MultiPolygonCoordsSeed {
    type Value = MultiPolygon<f64>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        d: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_seq(MultiPolygonCoordsVisitor)
    }
}

struct MultiPolygonCoordsVisitor;

impl<'de> Visitor<'de> for MultiPolygonCoordsVisitor {
    type Value = MultiPolygon<f64>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "an array of GeoJSON Polygons")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut polys: Vec<Polygon<f64>> = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(p) = seq.next_element_seed(PolygonCoordsSeed)? {
            polys.push(p);
        }
        Ok(MultiPolygon(polys))
    }
}

struct RingSeed;

impl<'de> DeserializeSeed<'de> for RingSeed {
    type Value = LineString<f64>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        d: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_seq(RingVisitor)
    }
}

struct RingVisitor;

impl<'de> Visitor<'de> for RingVisitor {
    type Value = LineString<f64>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "an array of [lon, lat] coordinate pairs")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut coords: Vec<Coord<f64>> = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(c) = seq.next_element_seed(CoordSeed)? {
            coords.push(c);
        }
        Ok(LineString::new(coords))
    }
}

struct CoordSeed;

impl<'de> DeserializeSeed<'de> for CoordSeed {
    type Value = Coord<f64>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        d: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_seq(CoordVisitor)
    }
}

struct CoordVisitor;

impl<'de> Visitor<'de> for CoordVisitor {
    type Value = Coord<f64>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "an array of two or more numbers (lon, lat, ...)")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let x: f64 = seq
            .next_element()?
            .ok_or_else(|| de::Error::custom("missing longitude"))?;
        let y: f64 = seq
            .next_element()?
            .ok_or_else(|| de::Error::custom("missing latitude"))?;
        // GeoJSON allows trailing values (elevation, M); discard them so
        // we don't fail on 3+ element coordinates.
        while seq.next_element::<de::IgnoredAny>()?.is_some() {}
        Ok(Coord { x, y })
    }
}

// ---- fallback for the rare "coordinates before type" ordering -----------

fn geom_from_value(kind: GeomKind, v: serde_json::Value) -> std::result::Result<RawGeom, String> {
    match kind {
        GeomKind::Other => Ok(RawGeom::Other),
        GeomKind::Polygon => polygon_from_value(v).map(RawGeom::Polygon),
        GeomKind::MultiPolygon => multipoly_from_value(v).map(RawGeom::MultiPolygon),
    }
}

fn polygon_from_value(v: serde_json::Value) -> std::result::Result<Polygon<f64>, String> {
    let rings = match v {
        serde_json::Value::Array(a) => a,
        _ => return Err("Polygon coordinates is not an array".into()),
    };
    let mut iter = rings.into_iter();
    let exterior = match iter.next() {
        Some(r) => ring_from_value(r)?,
        None => LineString::new(Vec::new()),
    };
    let mut interiors = Vec::new();
    for r in iter {
        interiors.push(ring_from_value(r)?);
    }
    Ok(Polygon::new(exterior, interiors))
}

fn multipoly_from_value(v: serde_json::Value) -> std::result::Result<MultiPolygon<f64>, String> {
    let polys = match v {
        serde_json::Value::Array(a) => a,
        _ => return Err("MultiPolygon coordinates is not an array".into()),
    };
    let mut out = Vec::with_capacity(polys.len());
    for p in polys {
        out.push(polygon_from_value(p)?);
    }
    Ok(MultiPolygon(out))
}

fn ring_from_value(v: serde_json::Value) -> std::result::Result<LineString<f64>, String> {
    let pts = match v {
        serde_json::Value::Array(a) => a,
        _ => return Err("Ring is not an array".into()),
    };
    let mut coords: Vec<Coord<f64>> = Vec::with_capacity(pts.len());
    for pt in pts {
        let arr = match pt {
            serde_json::Value::Array(a) => a,
            _ => return Err("Coordinate is not an array".into()),
        };
        let x = arr
            .first()
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "Coordinate missing or non-numeric longitude".to_string())?;
        let y = arr
            .get(1)
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "Coordinate missing or non-numeric latitude".to_string())?;
        coords.push(Coord { x, y });
    }
    Ok(LineString::new(coords))
}