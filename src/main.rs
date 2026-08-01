
use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::Parser;

use geo::algorithm::unary_union;
use geo::winding_order::Winding;
use geo::{Coord, Geometry, LineString, MultiPolygon, Polygon};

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

    /// Maximum polygons fed to a single `unary_union` call. `0` (the
    /// default) runs one global union — exact, matches what the legacy
    /// HEAD code produced, and is the assumption baked into the
    /// regression test. The boolean-op algorithm's working memory scales
    /// poorly with input size, however, and can exceed tens of GB on
    /// hundreds of thousands of polygons. Pass a positive value to
    /// spatially sort the inputs and union them in batches of this size,
    /// re-chunking the per-batch results across passes (alternating sort
    /// axis x/y) until convergence, with a final global union at the end
    /// to merge any disjoint remainder. Bounds peak working memory at the
    /// cost of a slightly different polygon count where complex multi-way
    /// overlaps can't all land in a single batch. Try `100`–`500` first
    /// if a single-union run OOMs; drop lower if it still OOMs.
    #[arg(long, default_value_t = 0)]
    max_batch: usize,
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

    // Collect polygons from ALL input files. For each file we read, orient,
    // and `unary_union` the file's polygons in isolation before adding them
    // to the global pool. The data is tile-structured (one file per tile),
    // so within a file there's heavy overlap that collapses easily —
    // typically dozens of polygons per file merge into one or a few. That
    // makes the global union's input dramatically smaller and avoids the
    // OOM behavior of `unary_union` on hundreds of thousands of inputs.
    let mut all_polys: Vec<Polygon<f64>> = Vec::new();
    let mut total_raw: usize = 0;

    for (idx, path) in input_files.iter().enumerate() {
        let mut file_polys: Vec<Polygon<f64>> = Vec::new();
        ingest_polygons(path, &mut file_polys)
            .with_context(|| format!("Failed to process input: {}", path.display()))?;

        if !file_polys.is_empty() {
            total_raw += file_polys.len();

            // Round BEFORE the per-file union — ensures all vertices are
            // on the 6dp grid even if any prior step (e.g. degenerate
            // collapses) shifted them. Ingest already rounds, so this is
            // mostly defensive.
            for p in file_polys.iter_mut() {
                round_polygon_in_place(p);
                orient_default_in_place(p);
            }

            // Per-file union via the same batched path the global union
            // uses, so `--max-batch N` bounds the per-file working memory
            // too. With the default `0` this is just a single `unary_union`
            // call (exact, no overhead) — appropriate for small files.
            // Pass a small positive value when individual files contain
            // hundreds of thousands of polygons.
            if v {
                eprintln!(
                    "[verbose t+{:7.1}s]   per-file union of {} ({} polys, max_batch={})",
                    t0.elapsed().as_secs_f64(),
                    path.display(),
                    file_polys.len(),
                    args.max_batch,
                );
            }
            let file_mp = batched_unary_union(file_polys, args.max_batch, false, t0);

            // Round AFTER the union — snaps intersection vertices created
            // by the sweep back to the 6dp grid so subsequent unions
            // across files see consistent precision.
            for mut p in file_mp.0 {
                round_polygon_in_place(&mut p);
                all_polys.push(p);
            }
        }

        if v && (idx + 1) % 2 == 0 {
            eprintln!(
                "[verbose t+{:7.1}s]   ingested + per-file unioned {}/{} files ({} raw polys -> {} accumulated)",
                t0.elapsed().as_secs_f64(),
                idx + 1,
                input_files.len(),
                total_raw,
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
        &format!(
            "all inputs read + per-file unioned ({} raw polys -> {} after per-file union)",
            total_raw,
            all_polys.len()
        ),
    );

    // Re-round BEFORE the global union and re-orient (no-op if already
    // CCW exterior). Per-file post-union rounding already snapped these
    // to the 6dp grid, so the round here is defensive.
    for poly in all_polys.iter_mut() {
        round_polygon_in_place(poly);
        orient_default_in_place(poly);
    }
    log_stage(v, t0, "rounded + oriented");

    // Dissolve via batched union when the polygon count exceeds
    // `--max-batch`. Spatially sorts inputs, unions in chunks, re-chunks
    // the per-chunk results, and repeats until convergence. Caps the
    // working-memory peak of any single `unary_union` call.
    let mut dissolved: MultiPolygon<f64> = batched_unary_union(all_polys, args.max_batch, v, t0);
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

    // Stream the FeatureCollection JSON directly from the `geo::MultiPolygon`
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

/// Compute a `unary_union` of `polys` using a hierarchical doubling strategy.
///
/// Each round:
///   1. Spatially sort by exterior-bbox center (alternating x/y axis).
///   2. Chunk into batches of the current size; `unary_union` each batch.
///   3. Round per-batch output to the 6dp grid so adjacent rounds' results
///      line up at intersection vertices.
///   4. Double the batch size for the next round.
///
/// As polygons merge round-by-round, the polygon count drops and the batch
/// size grows; eventually the batch size reaches the remaining polygon
/// count and a single final `unary_union` merges what's left (now a much
/// smaller set than the original input, so it can't OOM the way an
/// up-front single union would).
///
/// Doubling is the key to "fewest output polygons": each round's larger
/// batches catch overlaps that span the previous round's batch boundaries,
/// so polygons that wouldn't merge under a fixed small batch size do
/// eventually find each other.
///
/// Diminishing-returns termination still applies — two consecutive rounds
/// reducing the count by < 1% (floor 2) ends the loop early so we don't
/// churn on residual disjoint polygons.
///
/// `max_batch == 0` disables batching and runs a single global `unary_union`.
fn batched_unary_union(
    mut polys: Vec<Polygon<f64>>,
    max_batch: usize,
    verbose: bool,
    t0: Instant,
) -> MultiPolygon<f64> {
    if max_batch == 0 || polys.len() <= max_batch {
        let mp = unary_union(&polys);
        drop(polys);
        return mp;
    }

    let mut current_batch = max_batch.max(2);
    let mut sort_y = false; // first round sorts by x; alternates each round
    sort_polys(&mut polys, sort_y);
    log_stage(verbose, t0, "batched_union: initial sort (x) done");

    let mut round: usize = 0;
    let mut consecutive_no_progress: u32 = 0;

    loop {
        round += 1;
        let prev_len = polys.len();
        let batches = prev_len.div_ceil(current_batch);
        log_stage(
            verbose,
            t0,
            &format!(
                "batched_union round {} ({} polys, {} batch(es) of <= {}, sort axis={})",
                round,
                prev_len,
                batches,
                current_batch,
                if sort_y { "y" } else { "x" }
            ),
        );

        // If a single batch covers the whole set, do one final `unary_union`
        // on the lot. By this point the polygon count has been reduced
        // through earlier rounds, so this call is much smaller than the
        // original input would have been.
        if current_batch >= prev_len {
            let mp = unary_union(&polys);
            drop(polys);
            log_stage(
                verbose,
                t0,
                &format!(
                    "batched_union round {} final-single ({} polys -> {} output polys)",
                    round,
                    prev_len,
                    mp.0.len()
                ),
            );
            return mp;
        }

        let mut next: Vec<Polygon<f64>> = Vec::new();
        for (i, chunk) in polys.chunks(current_batch).enumerate() {
            let mp = unary_union(chunk);
            // Re-snap each per-batch output to the 6dp grid so the next
            // round sees consistent precision (intersection vertices from
            // the sweep are full f64 and won't line up with adjacent
            // batches' vertices otherwise).
            for mut p in mp.0 {
                round_polygon_in_place(&mut p);
                next.push(p);
            }
            if verbose && (i + 1) % 2000 == 0 {
                eprintln!(
                    "[verbose t+{:7.1}s]   round {} batch {}/{} done ({} polys produced so far)",
                    t0.elapsed().as_secs_f64(),
                    round,
                    i + 1,
                    batches,
                    next.len(),
                );
            }
        }
        log_stage(
            verbose,
            t0,
            &format!(
                "batched_union round {} done ({} -> {} polys, next batch will be {})",
                round,
                prev_len,
                next.len(),
                current_batch.saturating_mul(2),
            ),
        );

        // Hard-no-progress termination only: if a round merged exactly
        // zero polygons we treat that round as wasted. Two consecutive
        // zero-progress rounds (meaning even the doubled batch size
        // couldn't catch any new overlaps) ends the loop. We deliberately
        // *don't* apply a percentage threshold here — the user's goal is
        // the fewest output polygons possible, so every merge counts and
        // we let doubling keep growing until either everything is merged
        // (the final-single-union path above) or no merges remain.
        let reduction = prev_len.saturating_sub(next.len());
        if reduction == 0 {
            consecutive_no_progress += 1;
            if consecutive_no_progress >= 2 {
                log_stage(
                    verbose,
                    t0,
                    &format!(
                        "batched_union no merges in round {} ({} polys); returning as-is",
                        round,
                        next.len()
                    ),
                );
                return MultiPolygon::new(next);
            }
        } else {
            consecutive_no_progress = 0;
        }

        // Safety net: cap rounds to prevent pathological infinite loops.
        // `log2(2^50) = 50`-ish doublings is plenty of headroom past any
        // realistic input size.
        if round >= 50 {
            log_stage(
                verbose,
                t0,
                &format!(
                    "batched_union round cap reached at round {} ({} polys); returning as-is",
                    round,
                    next.len()
                ),
            );
            return MultiPolygon::new(next);
        }

        polys = next;
        // Double the batch size for the next round (capped to the current
        // polygon count so we don't overshoot — the next-round entry
        // check will then trigger the final single union).
        current_batch = current_batch.saturating_mul(2).min(polys.len());
        sort_y = !sort_y;
        sort_polys(&mut polys, sort_y);
    }
}

/// Sort polygons by the requested axis of their exterior-bbox center.
fn sort_polys(polys: &mut [Polygon<f64>], by_y: bool) {
    polys.sort_by(|a, b| {
        let (ka, kb) = if by_y {
            (bbox_center_y(a), bbox_center_y(b))
        } else {
            (bbox_center_x(a), bbox_center_x(b))
        };
        ka.partial_cmp(&kb).unwrap_or(Ordering::Equal)
    });
}

/// X-coordinate of the bounding-box center of a polygon's exterior ring.
fn bbox_center_x(p: &Polygon<f64>) -> f64 {
    let coords = &p.exterior().0;
    if coords.is_empty() {
        return 0.0;
    }
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    for c in coords {
        if c.x < min_x {
            min_x = c.x;
        }
        if c.x > max_x {
            max_x = c.x;
        }
    }
    (min_x + max_x) * 0.5
}

/// Y-coordinate of the bounding-box center of a polygon's exterior ring.
fn bbox_center_y(p: &Polygon<f64>) -> f64 {
    let coords = &p.exterior().0;
    if coords.is_empty() {
        return 0.0;
    }
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for c in coords {
        if c.y < min_y {
            min_y = c.y;
        }
        if c.y > max_y {
            max_y = c.y;
        }
    }
    (min_y + max_y) * 0.5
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
            match feat.geometry {
                Some(RawGeom::Polygon(mut p)) => {
                    // Snap each input polygon's vertices to a 6-decimal grid
                    // (≈11 cm) so near-coincident boundary vertices in
                    // adjacent tiles collide on the same grid points. Without
                    // this, `unary_union` treats edges that differ by 1 ULP
                    // of f64 as distinct and produces sliver gaps along tile
                    // boundaries (and unmerged seam polygons when batched).
                    round_polygon_in_place(&mut p);
                    out.push(p);
                }
                Some(RawGeom::MultiPolygon(mp)) => {
                    for mut p in mp.0 {
                        round_polygon_in_place(&mut p);
                        out.push(p);
                    }
                }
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

/// Convert a GeoJSON geometry to `geo::Geometry<f64>`, snap each resulting
/// polygon's vertices to a 6-decimal grid, and push into the vector.
/// Consumes `geom` — no clone.
fn push_geometry(polys: &mut Vec<Polygon<f64>>, geom: GjGeometry) -> Result<()> {
    let g: Geometry<f64> = Geometry::try_from(geom)
        .context("Failed converting GeoJSON geometry to geo::Geometry")?;

    match g {
        Geometry::Polygon(mut p) => {
            round_polygon_in_place(&mut p);
            polys.push(p);
        }
        Geometry::MultiPolygon(mp) => {
            for mut p in mp.0 {
                round_polygon_in_place(&mut p);
                polys.push(p);
            }
        }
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

/// Orient a polygon to default winding (exterior CCW, holes CW) in place —
/// reverses the existing `Vec<Coord>` only when needed, no fresh allocations.
fn orient_default_in_place(p: &mut Polygon<f64>) {
    p.exterior_mut(|ls: &mut LineString<f64>| ls.make_ccw_winding());
    p.interiors_mut(|interiors: &mut [LineString<f64>]| {
        for ls in interiors.iter_mut() {
            ls.make_cw_winding();
        }
    });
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