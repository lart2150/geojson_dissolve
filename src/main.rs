
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::Parser;

use geo::algorithm::unary_union;
use geo::orient::{Direction, Orient};
use geo::{Geometry, MultiPolygon, Polygon};

use geojson::{Feature, FeatureCollection, GeoJson, Geometry as GjGeometry, Value};

/// Dissolve (union) all polygonal geometries in a GeoJSON file,
/// write to an output .geojson file, and also write a Brotli-compressed
/// copy with `.br` appended.
#[derive(Parser, Debug)]
#[command(author, version, about)]
struct Args {
    /// Input GeoJSON file (Feature, FeatureCollection, or Geometry)
    input: PathBuf,

    /// Output GeoJSON filename (required). A .br file will also be written.
    #[arg(short, long)]
    out: PathBuf,

    /// Brotli compression quality (0–11, higher is smaller/slower; default 8)
    #[arg(long, default_value_t = 8)]
    br_quality: u32,

    /// Brotli window size as log2 (10–24). Larger windows can compress better on big files; default 22
    #[arg(long, default_value_t = 22)]
    br_lgwin: u32,
}

fn main() -> Result<()> {
    let args = Args::parse();

    // Read & parse GeoJSON
    let text = fs::read_to_string(&args.input)
        .with_context(|| format!("Failed to read input: {}", args.input.display()))?;
    let gj: GeoJson = text.parse().context("Failed to parse input as GeoJSON")?;

    // Collect all Polygons from the input (Polygon or MultiPolygon)
    let mut polys: Vec<Polygon<f64>> = collect_polygons(&gj)?;

    if polys.is_empty() {
        bail!("No Polygon/MultiPolygon geometries found in the input.");
    }

    // Ensure consistent winding (outer CCW, holes CW) before boolean ops
    polys = polys
        .into_iter()
        .map(|p| p.orient(Direction::Default))
        .collect();

    // Dissolve: efficient union of many polygons
    let dissolved: MultiPolygon<f64> = unary_union(&polys);

    // Convert back to GeoJSON
    let dissolved_value = Value::from(&dissolved); // requires geojson's `geo-types` feature
    let dissolved_geom = GjGeometry::new(dissolved_value);

    // Emit a single Feature with the dissolved geometry
    let out_feature = Feature {
        bbox: None,
        geometry: Some(dissolved_geom),
        id: None,
        properties: None,
        foreign_members: None,
    };

    let out_fc = FeatureCollection {
        bbox: None,
        features: vec![out_feature],
        foreign_members: None,
    };

    let serialized = GeoJson::FeatureCollection(out_fc).to_string();

    // Write plain GeoJSON
    fs::write(&args.out, &serialized)
        .with_context(|| format!("Failed to write {}", args.out.display()))?;

    // Write Brotli-compressed copy with `.br` appended
    let br_path = append_br(&args.out);
    write_brotli(&serialized, &br_path, args.br_quality, args.br_lgwin)?;

    eprintln!("Wrote:");
    eprintln!("  {}", args.out.display());
    eprintln!("  {}", br_path.display());

    Ok(())
}

/// Traverse any kind of GeoJSON and collect Polygon parts as `geo::Polygon<f64>`.
fn collect_polygons(gj: &GeoJson) -> Result<Vec<Polygon<f64>>> {
    let mut polys = Vec::new();

    match gj {
        GeoJson::Geometry(geom) => push_geometry(&mut polys, geom)?,
        GeoJson::Feature(feat) => {
            if let Some(ref geom) = feat.geometry {
                push_geometry(&mut polys, geom)?;
            }
        }
        GeoJson::FeatureCollection(fc) => {
            for feat in &fc.features {
                if let Some(ref geom) = feat.geometry {
                    push_geometry(&mut polys, geom)?;
                }
            }
        }
    }

    Ok(polys)
}

/// Convert a GeoJSON geometry to `geo::Geometry<f64>` and push polygons into the vector.
fn push_geometry(polys: &mut Vec<Polygon<f64>>, geom: &GjGeometry) -> Result<()> {
    // Fallible conversion from GeoJSON to geo::Geometry<f64>
    let g: Geometry<f64> = Geometry::try_from(geom.clone())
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

/// Compress `data` with Brotli and write to `br_path`.
fn write_brotli(data: &str, br_path: &PathBuf, quality: u32, lgwin: u32) -> Result<()> {
    let file = fs::File::create(br_path)
        .with_context(|| format!("Failed to create {}", br_path.display()))?;

    // Clamp to valid ranges
    let q = quality.min(11);
    let w = lgwin.clamp(10, 24);

    // Stream compression to file: writer, buffer_size, quality, lgwin
    let mut writer = brotli::CompressorWriter::new(file, 4096, q, w);
    writer
        .write_all(data.as_bytes())
        .context("Failed to write compressed data")?;
    writer.flush().ok();

    Ok(())
}
