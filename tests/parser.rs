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

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(file!())
        .parent()
        .unwrap()
        .join("fixtures")
        .join(name)
}

#[test]
fn generate_ttl() {
    let temp_dir = TempDir::new().unwrap();
    let temp_dir_path = temp_dir.path();
    let test_file = fixture("osm2rdf/dense_test1.osm.pbf");

    // Parse a test file, generating output files in the temp directory
    parser::parse(Args::parse_from([
        "osm2rdf",
        "parse",
        test_file.to_str().unwrap(),
        temp_dir_path.to_str().unwrap(),
        "--workers",
        "0",
        "--node-store",
        "memory",
    ]))
    .unwrap();

    let mut files: Vec<_> = fs::read_dir(temp_dir_path)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for file in files {
        let mut content = String::new();
        GzDecoder::new(fs::File::open(&file).unwrap())
            .read_to_string(&mut content)
            .unwrap();
        insta::with_settings!({ snapshot_suffix => file.file_name().unwrap().to_str().unwrap().to_string() }, {
            insta::assert_snapshot!(content);
        });
    }
}
