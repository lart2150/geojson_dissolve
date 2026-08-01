//! Integration tests for the `geojson_dissolve` binary.
//!
//! The fixtures under `test/` are gitignored (they are hundreds of MB of scan
//! data), so every test here skips itself when its inputs are missing rather
//! than failing on a fresh clone.
//!
//! Regenerate the byte-comparison reference whenever the algorithm changes:
//!   geojson_dissolve.exe \
//!     --out test/expectedOutput/vzw4glte.1.geojson \
//!     --br-quality 0 \
//!     test/input/32.*.geojson
//!
//! `cargo test` rebuilds the binary as needed and exposes its path via
//! `CARGO_BIN_EXE_geojson_dissolve`. The binary handles its own glob
//! expansion (`expand_inputs`), so a literal `*.geojson` argument is passed
//! through unchanged regardless of shell.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Run the binary to completion, or kill it and return `None` if it outlives
/// `timeout`.
///
/// The timeout is the point of this helper. The boolean-op engine can spin
/// forever on some inputs (see `dissolves_whole_layer_promptly`), and a test
/// that merely blocks would hang CI and leave an orphaned process chewing a
/// core — which is exactly what happens if you `wait()` without a deadline.
fn run_with_timeout(args: &[&str], timeout: Duration) -> Option<Output> {
    let bin = env!("CARGO_BIN_EXE_geojson_dissolve");
    let mut child = Command::new(bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to launch geojson_dissolve binary");

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().expect("failed to poll child") {
            Some(_) => {
                return Some(child.wait_with_output().expect("failed to collect output"));
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn manifest_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

/// Skip (rather than fail) when the gitignored fixtures are not present.
fn fixtures_present(paths: &[&Path]) -> bool {
    let missing: Vec<_> = paths.iter().filter(|p| !p.exists()).collect();
    if !missing.is_empty() {
        eprintln!("skipping: fixture(s) not present: {missing:?}");
        return false;
    }
    true
}

#[test]
fn dissolve_matches_reference_output() {
    let expected_path = manifest_path("test/expectedOutput/vzw4glte.1.geojson");
    let input_dir = manifest_path("test/input");
    if !fixtures_present(&[&expected_path, &input_dir]) {
        return;
    }

    let input_glob = format!("{}/test/input/32.*.geojson", env!("CARGO_MANIFEST_DIR"));
    // Isolated temp path so reruns don't clobber the reference. The binary
    // also writes a `.br` companion; only the plain `.geojson` is asserted on.
    let actual_path = std::env::temp_dir().join("geojson_dissolve_test_actual.geojson");
    let _ = std::fs::remove_file(&actual_path);

    let output = run_with_timeout(
        &[
            "--out",
            actual_path.to_str().expect("temp path is valid UTF-8"),
            "--br-quality",
            "0",
            &input_glob,
        ],
        Duration::from_secs(120),
    )
    .expect("dissolve of the 32.* subset did not finish within 120s");

    assert!(
        output.status.success(),
        "geojson_dissolve exited {}: \nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let actual = std::fs::read(&actual_path)
        .unwrap_or_else(|e| panic!("read actual output {}: {}", actual_path.display(), e));
    let expected = std::fs::read(&expected_path)
        .unwrap_or_else(|e| panic!("read expected output {}: {}", expected_path.display(), e));

    if actual != expected {
        let first_diff = first_diff_index(&actual, &expected);
        panic!(
            "output bytes differ from reference\n  \
             expected: {} bytes ({})\n  \
             actual:   {} bytes ({})\n  \
             first diff at byte offset {}\n  \
             expected window: {:?}\n  \
             actual   window: {:?}",
            expected.len(),
            expected_path.display(),
            actual.len(),
            actual_path.display(),
            first_diff,
            window(&expected, first_diff),
            window(&actual, first_diff),
        );
    }
}

/// Guards the failure that made a whole scan unprocessable: dissolving all 221
/// `vzw4glte.1` tiles used to abort with a single ~204 GiB allocation request
/// under `geo` 0.32 / i_overlay 4.0.x, and to run without ever finishing under
/// geo 0.33 / i_overlay 4.5.x once the inputs were pre-merged per file.
///
/// It fails two ways that both matter: the timeout catches an engine that has
/// started looping, and a non-zero exit catches the allocation blow-up.
/// Correct behaviour is under ten seconds on a normal machine.
///
/// If this starts failing, suspect an i_overlay downgrade, or new code that
/// unions a *subset* of the inputs (per-file or batched pre-merging) rather
/// than making one call with everything. Subsets are not safer — a single one
/// of these tiles on its own (`20.45.vzw4glte.1.geojson`) still sends every
/// i_overlay version tried, up to and including 7.0.3, into an infinite loop,
/// while all 221 together dissolve in seconds.
#[test]
fn dissolves_whole_layer_promptly() {
    let input_dir = manifest_path("test/input");
    if !fixtures_present(&[&input_dir]) {
        return;
    }
    let input_glob = format!(
        "{}/test/input/*.vzw4glte.1.geojson",
        env!("CARGO_MANIFEST_DIR")
    );
    let out = std::env::temp_dir().join("geojson_dissolve_whole_layer.geojson");
    let _ = std::fs::remove_file(&out);

    let output = run_with_timeout(
        &[
            "--out",
            out.to_str().expect("temp path is valid UTF-8"),
            "--br-quality",
            "0",
            &input_glob,
        ],
        Duration::from_secs(180),
    )
    .expect(
        "dissolving the full vzw4glte.1 layer did not finish within 180s -- \
         the boolean-op engine is looping again",
    );

    assert!(
        output.status.success(),
        "dissolve of the full layer exited {} (an abort here means the \
         unbounded-allocation bug is back)\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    let written = std::fs::metadata(&out).expect("output file was not written");
    assert!(
        written.len() > 10_000_000,
        "output is implausibly small ({} bytes) for a 221-tile layer",
        written.len()
    );
}

/// Real-data regression on a committed fixture, so CI covers actual scan data
/// rather than only synthetic squares.
///
/// The fixture is the 3x3 block of zoom-7 `spacex.9` tiles around the coverage
/// gap over West Virginia (x 34-36, y 48-50, ~750 KB). It was chosen because
/// it is small but geometrically demanding: 2,053 input polygons collapse into
/// a single polygon whose exterior is just the block's outline, leaving the
/// 240-point gap as an interior hole. That makes it sensitive to the things
/// most likely to break — merging, hole emission, and ring winding — and the
/// byte comparison additionally pins coordinate formatting across platforms.
///
/// To regenerate after an intentional algorithm change:
///   geojson_dissolve --out tests/fixtures/spacex-dissolved.geojson \
///     --br-quality 0 tests/fixtures/spacex/*.geojson
///   rm tests/fixtures/spacex-dissolved.geojson.br
#[test]
fn dissolves_committed_spacex_fixture() {
    let dir = manifest_path("tests/fixtures/spacex");
    let expected_path = manifest_path("tests/fixtures/spacex-dissolved.geojson");
    if !fixtures_present(&[&dir, &expected_path]) {
        return;
    }

    // Explicit, sorted paths rather than a glob: input order can affect the
    // order of polygons in the output, and the assertion below is byte-exact.
    let mut inputs: Vec<String> = std::fs::read_dir(&dir)
        .expect("read fixture dir")
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension()? == "geojson").then(|| p.to_str().map(str::to_string))?
        })
        .collect();
    inputs.sort();
    assert_eq!(inputs.len(), 9, "expected 9 fixture tiles");

    let out = std::env::temp_dir().join("geojson_dissolve_spacex_fixture.geojson");
    let _ = std::fs::remove_file(&out);
    let mut args: Vec<&str> = vec!["--out", out.to_str().expect("utf-8 path"), "--br-quality", "0"];
    args.extend(inputs.iter().map(|s| s.as_str()));

    let output = run_with_timeout(&args, Duration::from_secs(120))
        .expect("spacex fixture dissolve did not finish within 120s");
    assert!(
        output.status.success(),
        "exited {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );

    let actual = std::fs::read_to_string(&out).expect("read output");
    let v: serde_json::Value = serde_json::from_str(&actual).expect("output is valid JSON");
    let polys = v["features"][0]["geometry"]["coordinates"]
        .as_array()
        .expect("coordinates array");
    assert_eq!(polys.len(), 1, "the block should dissolve to a single polygon");
    assert_eq!(
        polys[0].as_array().expect("polygon array").len(),
        2,
        "expected exactly one interior hole (the West Virginia coverage gap)"
    );

    let expected = std::fs::read_to_string(&expected_path).expect("read reference");
    assert!(
        actual == expected,
        "output differs from tests/fixtures/spacex-dissolved.geojson \
         ({} bytes vs {} expected). If this change is intentional, regenerate \
         the reference per the comment above this test.",
        actual.len(),
        expected.len(),
    );
}

/// End-to-end check on geometry generated by the test itself.
///
/// The other two tests need the gitignored `test/` fixtures and skip without
/// them, which would leave CI running no functional coverage at all. This one
/// builds its own inputs, so it exercises the whole pipeline — glob-free multi
/// file ingest, the union, ring orientation, 6dp rounding, the tee writer and
/// the Brotli companion — anywhere, in about a millisecond.
#[test]
fn dissolves_self_contained_inputs() {
    let dir = std::env::temp_dir().join("geojson_dissolve_smoke");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");

    // Two overlapping squares that must merge into one polygon, plus a third
    // well away from them that must survive as its own polygon.
    let square = |x: f64, y: f64, w: f64| {
        format!(
            r#"{{"type":"FeatureCollection","features":[{{"type":"Feature","properties":null,
               "geometry":{{"type":"Polygon","coordinates":[[[{x},{y}],[{x2},{y}],[{x2},{y2}],[{x},{y2}],[{x},{y}]]]}}}}]}}"#,
            x = x, y = y, x2 = x + w, y2 = y + w
        )
    };
    let inputs = [
        ("a.geojson", square(0.0, 0.0, 2.0)),
        ("b.geojson", square(1.0, 1.0, 2.0)), // overlaps a
        ("c.geojson", square(10.0, 10.0, 1.0)), // disjoint
    ];
    let mut paths = Vec::new();
    for (name, body) in &inputs {
        let p = dir.join(name);
        std::fs::write(&p, body).expect("write input");
        paths.push(p.to_str().expect("utf-8 path").to_string());
    }

    let out = dir.join("dissolved.geojson");
    let mut args: Vec<&str> = vec!["--out", out.to_str().expect("utf-8 path"), "--br-quality", "0"];
    args.extend(paths.iter().map(|s| s.as_str()));

    let output = run_with_timeout(&args, Duration::from_secs(60))
        .expect("self-contained dissolve did not finish within 60s");
    assert!(
        output.status.success(),
        "exited {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );

    let text = std::fs::read_to_string(&out).expect("read output");
    let v: serde_json::Value = serde_json::from_str(&text).expect("output is valid JSON");
    assert_eq!(v["type"], "FeatureCollection");
    let geom = &v["features"][0]["geometry"];
    assert_eq!(geom["type"], "MultiPolygon");

    let polys = geom["coordinates"].as_array().expect("coordinates array");
    assert_eq!(
        polys.len(),
        2,
        "expected the two overlapping squares to merge and the disjoint one to \
         remain, i.e. 2 polygons; got {}",
        polys.len()
    );

    // The merged L-shape has 8 corners (+1 repeated to close); the lone square
    // has 4 (+1). Anything else means the union or the writer is wrong.
    let mut ring_lens: Vec<usize> = polys
        .iter()
        .map(|p| p[0].as_array().expect("ring array").len())
        .collect();
    ring_lens.sort_unstable();
    assert_eq!(ring_lens, vec![5, 9], "unexpected ring vertex counts");

    // Every ring must be explicitly closed, as GeoJSON requires.
    for poly in polys {
        for ring in poly.as_array().expect("polygon array") {
            let pts = ring.as_array().expect("ring array");
            assert_eq!(pts[0], pts[pts.len() - 1], "ring is not closed");
        }
    }

    let br = std::fs::metadata(dir.join("dissolved.geojson.br")).expect("no .br companion written");
    assert!(br.len() > 0, ".br companion is empty");

    let _ = std::fs::remove_dir_all(&dir);
}

fn first_diff_index(a: &[u8], b: &[u8]) -> usize {
    a.iter()
        .zip(b.iter())
        .position(|(x, y)| x != y)
        .unwrap_or(a.len().min(b.len()))
}

fn window(buf: &[u8], at: usize) -> String {
    let start = at.saturating_sub(20);
    let end = (at + 80).min(buf.len());
    String::from_utf8_lossy(&buf[start..end]).into_owned()
}
