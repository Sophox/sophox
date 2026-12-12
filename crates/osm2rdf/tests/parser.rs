use std::fs;
use std::panic::catch_unwind;
use std::path::PathBuf;

use clap::Parser as _;
use flate2::read::GzDecoder;
use insta::glob;
use osm2rdf::Args;
use osm2rdf::parser::{self, ConvertOptions, Statement};
use osm2rdf::utils::Element;
use osmflow::PbfReader;
use std::io::Read as _;
use tempfile::TempDir;

fn sorted(mut statements: Vec<Statement>) -> Vec<Statement> {
    // Blocks are converted on many threads, in any order
    let rank = |e: Element| match e {
        Element::Node => 0,
        Element::Way => 1,
        Element::Relation => 2,
    };
    statements.sort_by_key(|s| (rank(s.elem), s.id, s.ts));
    statements
}

#[test]
fn decode_osm_pbf_files() {
    glob!("../tests/fixtures", "**/*.os*.pbf", |file| {
        if catch_unwind(|| {
            let reader = PbfReader::open(file).unwrap();
            let opts = ConvertOptions {
                way_geo: true,
                add_rel_loc: true,
                geometry: true,
                max_geometry_bytes: usize::MAX,
            };
            let (result, _stats) = parser::convert_to_vec(&reader, opts).unwrap();
            insta::assert_debug_snapshot!(sorted(result));
        })
        .is_err()
        {
            panic!("Error while parsing file {}", file.display());
        }
    });
}

/// Without `--add-rel-loc`, relations have no `osmm:loc`, and nothing else differs.
#[test]
fn rel_loc_is_the_only_difference() {
    let file = fixture("osm2rdf/dense_test1.osm.pbf");
    let reader = PbfReader::open(file).unwrap();
    let run = |add_rel_loc| {
        let opts = ConvertOptions {
            way_geo: true,
            add_rel_loc,
            geometry: true,
            max_geometry_bytes: usize::MAX,
        };
        sorted(parser::convert_to_vec(&reader, opts).unwrap().0)
    };
    let (with, without) = (run(true), run(false));
    assert_eq!(with.len(), without.len());
    let mut found = 0;
    for (a, b) in with.iter().zip(&without) {
        let stripped: String = a
            .val
            .buf
            .lines()
            .filter(|l| !(a.elem == Element::Relation && l.starts_with("osmm:loc ")))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(stripped, b.val.buf, "{:?} {}", a.elem, a.id);
        found += usize::from(stripped != a.val.buf);
    }
    assert!(found > 0, "some relation should get a location");
}

/// Geometries are an addition: without them the statements are the same, so that `--skip-geometry` is the old output.
#[test]
fn geometry_is_the_only_difference() {
    let reader = PbfReader::open(fixture("osm2rdf/dense_geometry.osm.pbf")).unwrap();
    let run = |geometry| {
        let opts = ConvertOptions {
            way_geo: true,
            add_rel_loc: true,
            geometry,
            max_geometry_bytes: usize::MAX,
        };
        sorted(parser::convert_to_vec(&reader, opts).unwrap().0)
    };
    let (with, without) = (run(true), run(false));
    assert_eq!(with.len(), without.len());
    let mut found = 0;
    for (a, b) in with.iter().zip(&without) {
        let stripped: String = a
            .val
            .buf
            .lines()
            .filter(|l| {
                !(l.starts_with("geo:hasGeometry ")
                    || l.starts_with("geo:asWKT ")
                    || l.starts_with("<https://www.openstreetmap.org/geom/"))
            })
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(stripped, b.val.buf, "{:?} {}", a.elem, a.id);
        found += usize::from(stripped != a.val.buf);
    }
    // 8 ways and 4 relations have one; the fixture's other ways and relations, and all its nodes, do not
    assert_eq!(found, 12);
}

/// Geometries that cannot be built are left out and counted.
#[test]
fn geometry_statistics() {
    let reader = PbfReader::open(fixture("osm2rdf/dense_geometry.osm.pbf")).unwrap();
    let opts = ConvertOptions {
        way_geo: true,
        add_rel_loc: true,
        geometry: true,
        max_geometry_bytes: usize::MAX,
    };
    let (_, stats) = parser::convert_to_vec(&reader, opts).unwrap();
    // way 120 has a node that is not in the file, and multipolygon 204 a way that is not
    assert_eq!(
        (
            stats.geometries,
            stats.geometry_missing_data,
            stats.geometry_invalid
        ),
        (12, 2, 0)
    );
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Converts a fixture with the `osm2rdf parse` command, and returns each output file's name and its decompressed content.
fn convert_to_ttl(name: &str, extra_args: &[&str]) -> Vec<(String, String)> {
    let temp_dir = TempDir::new().unwrap();
    let temp_dir_path = temp_dir.path();
    let test_file = fixture(name);

    let mut args = vec![
        "osm2rdf",
        "parse",
        test_file.to_str().unwrap(),
        temp_dir_path.to_str().unwrap(),
        "--workers",
        "0",
        "--node-store",
        "memory",
    ];
    args.extend_from_slice(extra_args);
    parser::parse(Args::parse_from(args)).unwrap();

    let mut files: Vec<_> = fs::read_dir(temp_dir_path)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|file| {
            let mut content = String::new();
            GzDecoder::new(fs::File::open(&file).unwrap())
                .read_to_string(&mut content)
                .unwrap();
            (
                file.file_name().unwrap().to_str().unwrap().to_string(),
                content,
            )
        })
        .collect()
}

/// The expected TTL of every `osm2rdf` fixture extract, as insta snapshots.
#[test]
fn generate_ttl() {
    for name in [
        "dense_test1.osm.pbf",
        "dense_sophox.osm.pbf",
        "dense_geometry.osm.pbf",
    ] {
        let stem = name
            .trim_end_matches(".osm.pbf")
            .trim_start_matches("dense_");
        for (file, content) in convert_to_ttl(&format!("osm2rdf/{name}"), &[]) {
            // test1 keeps its original snapshot name
            let suffix = if stem == "test1" {
                file
            } else {
                format!("{stem}__{file}")
            };
            insta::with_settings!({ snapshot_suffix => suffix }, {
                insta::assert_snapshot!(content);
            });
        }
    }
}

/// Splits TTL into its prefix header and a map from each subject to its statements, ignoring object order in a file.
fn ttl_blocks(ttl: &str) -> (String, std::collections::BTreeMap<String, Vec<String>>) {
    let (header, body) = ttl.split_once("\n\n").unwrap();
    let mut blocks = std::collections::BTreeMap::new();
    for block in body.split("\n\n").map(str::trim).filter(|b| !b.is_empty()) {
        let mut lines = block.lines().map(str::to_string);
        let subject = lines.next().unwrap();
        assert!(
            blocks.insert(subject.clone(), lines.collect()).is_none(),
            "duplicate subject {subject}"
        );
    }
    (header.to_string(), blocks)
}

/// The Python importer is the spec: without relation locations, which Python adds later, the output must be the same.
#[test]
fn same_as_python_importer() {
    let rust: String = convert_to_ttl(
        "osm2rdf/dense_sophox.osm.pbf",
        &["--add-rel-loc=false", "--skip-geometry"],
    )
    .into_iter()
    .map(|(_, content)| content)
    .collect();
    let python = fs::read_to_string(fixture("osm2rdf/python/dense_sophox.ttl")).unwrap();
    let (rust_header, rust_blocks) = ttl_blocks(&rust);
    let (python_header, python_blocks) = ttl_blocks(&python);
    assert_eq!(rust_header, python_header);
    assert_eq!(rust_blocks, python_blocks);
}

/// `parse ... -` writes only Turtle to stdout, the same as the files hold, and the statistics go to stderr.
#[test]
fn stream_to_stdout_matches_the_files() {
    use std::io::Read as _;
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_osm2rdf");
    let pbf = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/osm2rdf/dense_sophox.osm.pbf"
    );
    let dir = tempfile::tempdir().unwrap();
    let status = Command::new(bin)
        .args(["parse", "--node-store", "memory", "-m", "1000", pbf])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(status.status.success());
    let mut files = String::new();
    flate2::read::GzDecoder::new(
        std::fs::File::open(dir.path().join("osm-000001.ttl.gz")).unwrap(),
    )
    .read_to_string(&mut files)
    .unwrap();

    let out = Command::new(bin)
        .args(["parse", "--node-store", "memory", pbf, "-"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stream = String::from_utf8(out.stdout).unwrap();
    let sorted = |s: &str| {
        let mut v: Vec<_> = s.split("\n\n").map(str::to_string).collect();
        v.sort();
        v
    };
    assert_eq!(sorted(&stream), sorted(&files));
    assert!(!stream.contains("Run statistics"));
    assert_eq!(stream.matches("@prefix schema:").count(), 1);
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("Run statistics")
    );
}
