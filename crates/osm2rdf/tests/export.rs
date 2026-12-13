//! `osm2rdf export`: the Turtle made from a state must be the triples that `parse` makes of the same data, including
//! after the state has applied replication diffs; and an index made from it must be one that `update` goes on with.
//! These run the binary, as an operator does.

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use osm2rdf::rdf;
use osm2rdf::render::Options;
use osm2rdf::sparql::{self, format_applied};
use osm2rdf::update::{HALT, IN_FLIGHT, QleverSink};
use osmflow_state::osmflow::osc::Replication;
use osmflow_state::{FollowOpts, State};
use tempfile::TempDir;

mod common;
use common::copy_gzipped;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Runs `osm2rdf` with `args`.
fn osm2rdf(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_osm2rdf"))
        .args(args)
        .output()
        .unwrap()
}

/// Runs `osm2rdf` and fails with its messages if it does.
fn run(args: &[&str]) -> Output {
    let output = osm2rdf(args);
    assert!(
        output.status.success(),
        "osm2rdf {args:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// A Turtle document, as the sets that the tests compare.
#[derive(Debug, Default)]
struct Turtle {
    /// The lines of the prefix block.
    header: Vec<String>,
    /// Every statement, as `subject predicate-and-object`, sorted.
    triples: Vec<String>,
    /// `osmroot: schema:dateModified` statements.
    modified: Vec<String>,
    /// `osmroot: osmm:applied` statements.
    markers: Vec<String>,
}

/// Reads what `parse` and `export` write: a block of prefixes, then for each object its subject on a line of its own
/// and its statements as lines of a predicate and an object, and for the dataset `osmroot:` lines.
fn read_turtle(text: &str) -> Turtle {
    let mut turtle = Turtle::default();
    let mut subject = String::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        if line.starts_with("@prefix") {
            turtle.header.push(line.to_owned());
        } else if line.starts_with("osmroot: schema:dateModified") {
            turtle.modified.push(line.to_owned());
        } else if line.starts_with("osmroot: osmm:applied") {
            turtle.markers.push(line.to_owned());
        } else if line.contains(' ') {
            turtle.triples.push(format!("{subject} {line}"));
        } else {
            subject = line.to_owned();
        }
    }
    turtle.triples.sort();
    turtle
}

/// A copy of a replication directory in `dir`, as a server serves it.
fn replication(from: &Path, dir: &Path) -> PathBuf {
    let to = dir.join("replication");
    copy_gzipped(from, &to);
    to
}

/// Makes a state of `pbf` in `dir`, at sequence 1 of `replication`, with `init_flags`; returns its path.
fn init_state(pbf: &Path, replication: &Path, dir: &Path, init_flags: &[&str]) -> PathBuf {
    let state = dir.join("state");
    let (state_arg, replication_arg) = (state.to_str().unwrap(), replication.to_str().unwrap());
    let mut args = vec![
        "init-state",
        "--state-dir",
        state_arg,
        "--replication-url",
        replication_arg,
        "--sequence",
        "1",
    ];
    args.extend_from_slice(init_flags);
    args.push(pbf.to_str().unwrap());
    run(&args);
    state
}

fn export(state: &Path, dir: &Path, flags: &[&str]) -> String {
    let out = dir.join("export.ttl");
    let mut args = vec![
        "export",
        "--state-dir",
        state.to_str().unwrap(),
        "--workers",
        "3",
    ];
    args.extend_from_slice(flags);
    args.push(out.to_str().unwrap());
    run(&args);
    fs::read_to_string(out).unwrap()
}

fn parse(pbf: &Path, flags: &[&str]) -> String {
    let mut args = vec!["parse", "--node-store", "memory"];
    args.extend_from_slice(flags);
    args.push(pbf.to_str().unwrap());
    args.push("-");
    String::from_utf8(run(&args).stdout).unwrap()
}

/// What the flag sets of the parity tests are: the defaults, and the options that change what is written.
const FLAG_SETS: [&[&str]; 2] = [&[], &["--max-geometry-bytes", "16384", "--add-rel-loc"]];

/// The fixtures that `init-state` refuses, as it must.
const NOT_STATES: [&str; 4] = [
    "libosmium/examples_t_road_length_road.osm.pbf",
    "libosmium/t_io_deleted_nodes.osh.pbf",
    "osm2rdf/dense_delete.osh.pbf",
    "osm2rdf/nodense_delete.osh.pbf",
];

/// Every PBF file under `dir`, sorted.
fn pbf_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            pbf_files(&path, found);
        } else if path.extension().is_some_and(|e| e == "pbf") {
            found.push(path);
        }
    }
    found.sort();
}

/// Compares what `export` has with what `parse` has, and says what differs.
fn differences(exported: &str, parsed: &str) -> Option<String> {
    let (exported, parsed) = (read_turtle(exported), read_turtle(parsed));
    // `parse` writes nothing at all for data with no statements, where an export always has the prefixes and the marker
    if !parsed.header.is_empty() {
        assert_eq!(exported.header, parsed.header);
    }
    if exported.triples == parsed.triples {
        return None;
    }
    let only = |a: &Turtle, b: &Turtle| {
        a.triples
            .iter()
            .filter(|t| b.triples.binary_search(t).is_err())
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
    };
    Some(format!(
        "{} triples exported, {} parsed; only in the export: {:#?}; only in parse: {:#?}",
        exported.triples.len(),
        parsed.triples.len(),
        only(&exported, &parsed),
        only(&parsed, &exported)
    ))
}

/// The time of a stream's state `sequence`, as the document of an export has it.
fn modified_line(replication: &Path, sequence: &str) -> String {
    let state = fs::read_to_string(replication.join(sequence)).unwrap();
    let time = state
        .lines()
        .find_map(|l| l.strip_prefix("timestamp="))
        .unwrap()
        .replace('\\', "");
    format!("osmroot: schema:dateModified \"{time}\"^^xsd:dateTime .")
}

#[test]
fn an_export_has_the_triples_of_parse_for_every_fixture() {
    let mut files = Vec::new();
    pbf_files(&fixtures(), &mut files);
    let replication_dir = TempDir::new().unwrap();
    let replication = replication(
        &fixtures().join("update/basic/replication"),
        replication_dir.path(),
    );
    let mut failures = Vec::new();
    let mut skipped = 0;
    for pbf in &files {
        let tmp = TempDir::new().unwrap();
        let init = osm2rdf(&[
            "init-state",
            "--state-dir",
            tmp.path().join("state").to_str().unwrap(),
            "--replication-url",
            replication.to_str().unwrap(),
            "--sequence",
            "1",
            pbf.to_str().unwrap(),
        ]);
        let name = pbf.strip_prefix(fixtures()).unwrap().display().to_string();
        if !init.status.success() {
            // These are no state: a file that is not sorted by type and ID, and history files, which have no one
            // current version of an object (and deleted nodes with no location)
            assert!(NOT_STATES.contains(&name.as_str()), "{name}: {init:?}");
            skipped += 1;
            continue;
        }
        let state = tmp.path().join("state");
        for flags in FLAG_SETS {
            let exported = export(&state, tmp.path(), flags);
            let parsed = parse(pbf, flags);
            if let Some(difference) = differences(&exported, &parsed) {
                failures.push(format!("{name} {flags:?}: {difference}"));
            }
            // The dataset's own statements are the state's: the time of its position, and its marker
            let turtle = read_turtle(&exported);
            assert_eq!(
                turtle.modified,
                [modified_line(&replication, "000/000/001.state.txt")],
                "{name}"
            );
            assert_eq!(turtle.markers.len(), 1, "{name}");
        }
    }
    assert_eq!(skipped, NOT_STATES.len());
    assert!(files.len() > 20, "{} fixtures", files.len());
    assert!(failures.is_empty(), "{:#?}", failures);
}

/// The update scenarios: an index made from the state after the diffs is the index of the new file.
#[test]
fn an_export_after_the_diffs_has_the_triples_of_parse_of_the_new_file() {
    let scenarios = fixtures().join("update");
    let mut checked = 0;
    for entry in fs::read_dir(&scenarios).unwrap() {
        let scenario = entry.unwrap().path();
        let (old, new) = (scenario.join("old.osm.pbf"), scenario.join("new.osm.pbf"));
        if !old.is_file() || !new.is_file() {
            continue;
        }
        let name = scenario.file_name().unwrap().to_string_lossy().into_owned();
        let tmp = TempDir::new().unwrap();
        let replication = replication(&scenario.join("replication"), tmp.path());
        let state = init_state(&old, &replication, tmp.path(), &[]);
        run(&[
            "catch-up",
            "--state-dir",
            state.to_str().unwrap(),
            "--replication-url",
            replication.to_str().unwrap(),
        ]);
        let latest = fs::read_to_string(replication.join("state.txt")).unwrap();
        let last = latest
            .lines()
            .find_map(|l| l.strip_prefix("sequenceNumber="))
            .unwrap()
            .parse::<u64>()
            .unwrap();
        for flags in FLAG_SETS {
            let exported = export(&state, tmp.path(), flags);
            let parsed = parse(&new, flags);
            if let Some(difference) = differences(&exported, &parsed) {
                panic!("{name} {flags:?}: {difference}");
            }
            let turtle = read_turtle(&exported);
            assert_eq!(
                turtle.modified,
                [modified_line(&replication, "state.txt")],
                "{name}"
            );
            let marker = turtle.markers.concat();
            assert!(
                marker.ends_with(&format!(":{last}\" .")),
                "{name}: {marker}"
            );
        }
        checked += 1;
    }
    assert!(checked >= 3, "{checked} scenarios");
}

#[test]
fn a_state_without_tags_cannot_be_exported() {
    let tmp = TempDir::new().unwrap();
    let replication = replication(&fixtures().join("update/basic/replication"), tmp.path());
    let state = init_state(
        &fixtures().join("update/basic/old.osm.pbf"),
        &replication,
        tmp.path(),
        &["--no-tags"],
    );
    let out = tmp.path().join("export.ttl");
    let output = osm2rdf(&[
        "export",
        "--state-dir",
        state.to_str().unwrap(),
        out.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("keeps no tags"), "{error}");
    assert!(!out.exists(), "nothing is written");
}

#[test]
fn files_an_updater_leaves_stop_an_export_and_a_catch_up() {
    let tmp = TempDir::new().unwrap();
    let replication = replication(&fixtures().join("update/basic/replication"), tmp.path());
    let state = init_state(
        &fixtures().join("update/basic/old.osm.pbf"),
        &replication,
        tmp.path(),
        &[],
    );
    for file in [HALT, IN_FLIGHT] {
        let path = state.join(file);
        fs::write(&path, "a request failed\n").unwrap();
        for command in ["export", "catch-up"] {
            let out = tmp.path().join("export.ttl");
            let mut args = vec![command, "--state-dir", state.to_str().unwrap()];
            if command == "export" {
                args.push(out.to_str().unwrap());
            } else {
                args.extend(["--replication-url", replication.to_str().unwrap()]);
            }
            let output = osm2rdf(&args);
            assert!(!output.status.success(), "{command} with {file}");
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains(file), "{command} with {file}: {error}");
        }
        fs::remove_file(&path).unwrap();
    }
    // Without them, both go ahead
    run(&[
        "catch-up",
        "--state-dir",
        state.to_str().unwrap(),
        "--replication-url",
        replication.to_str().unwrap(),
    ]);
}

/// A failed export is not a whole index: it must not end with the time and the marker, which `update` would trust.
#[test]
fn a_failed_export_has_no_marker_and_fails() {
    let tmp = TempDir::new().unwrap();
    let replication = replication(&fixtures().join("update/basic/replication"), tmp.path());
    let state = init_state(
        &fixtures().join("update/basic/old.osm.pbf"),
        &replication,
        tmp.path(),
        &[],
    );
    let out = tmp.path().join("export.ttl");
    let output = Command::new(env!("CARGO_BIN_EXE_osm2rdf"))
        .env("OSM2RDF_TEST_FAIL_EXPORT_AFTER", "1")
        .args(["export", "--workers", "1", "--state-dir"])
        .arg(&state)
        .arg(&out)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = fs::read_to_string(&out).unwrap();
    assert!(
        !text.contains("osmm:applied") && !text.contains("dateModified"),
        "{text}"
    );
    // The same export, not failed, has them
    let whole = export(&state, tmp.path(), &[]);
    assert!(whole.contains("osmm:applied"));
}

#[test]
fn an_export_goes_to_stdout_with_the_log_on_stderr() {
    let tmp = TempDir::new().unwrap();
    let replication = replication(&fixtures().join("update/basic/replication"), tmp.path());
    let state = init_state(
        &fixtures().join("update/basic/old.osm.pbf"),
        &replication,
        tmp.path(),
        &[],
    );
    let output = run(&["export", "--state-dir", state.to_str().unwrap(), "-"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with(&rdf::file_header()), "{text}");
    assert_eq!(read_turtle(&text).markers.len(), 1);
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.contains("Run statistics") && log.contains("added_ways"),
        "{log}"
    );
}

/// A QLever that answers `requests` requests, a query for the marker with `marker` as a TSV result and anything else
/// with an empty success, and records their bodies.
fn fake_qlever(
    requests: usize,
    marker: String,
) -> (String, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&bodies);
    let server = thread::spawn(move || {
        for _ in 0..requests {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let answer = if body.contains("SELECT ?m") {
                marker.as_str()
            } else {
                ""
            };
            recorded.lock().unwrap().push(body);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
            reader.into_inner().write_all(response.as_bytes()).unwrap();
        }
    });
    (url, bodies, server)
}

/// The index made from an export has the marker of the state, so `update` goes on with the next diff: it sends that
/// one batch, and does not halt or refuse the index.
#[test]
fn an_updater_continues_from_the_marker_of_an_export() {
    let scenario = fixtures().join("update/sequence");
    let tmp = TempDir::new().unwrap();
    let replication = replication(&scenario.join("replication"), tmp.path());
    // The stream has published up to the diff 3, of its 4
    let published = fs::read_to_string(replication.join("state.txt")).unwrap();
    let third = fs::read_to_string(replication.join("000/000/003.state.txt")).unwrap();
    fs::write(replication.join("state.txt"), third).unwrap();

    let state = init_state(&scenario.join("old.osm.pbf"), &replication, tmp.path(), &[]);
    run(&[
        "catch-up",
        "--state-dir",
        state.to_str().unwrap(),
        "--replication-url",
        replication.to_str().unwrap(),
    ]);
    let exported = export(&state, tmp.path(), &[]);
    let at = State::open(&state).unwrap().position().unwrap();
    assert_eq!(at.sequence, 3);

    // What QLever answers once it has the export's triples: the marker in them, as the query returns it
    let text = read_turtle(&exported).markers.concat();
    let value = text
        .strip_prefix("osmroot: osmm:applied ")
        .and_then(|t| t.strip_suffix(" ."))
        .unwrap();
    let marker = format!("?m\n{value}\n");
    assert_eq!(
        sparql::parse_marker(&marker).unwrap().map(format_applied),
        Some(format!("{}:{}:{}", at.id, at.revision, at.sequence))
    );
    drop(at);

    // The 4th diff is published, and `update` runs
    fs::write(replication.join("state.txt"), published).unwrap();
    let (url, bodies, server) = fake_qlever(2, marker);
    let mut state = State::open(&state).unwrap();
    let applied_before = state.position().unwrap();
    let mut sink = QleverSink::new(
        &url,
        None,
        Options {
            way_geo: true,
            add_rel_loc: true,
            geometry: true,
            max_geometry_bytes: usize::MAX,
        },
        tmp.path().join("state").as_path(),
        applied_before.timestamp,
    )
    .unwrap();
    let opts = FollowOpts {
        once: true,
        ..FollowOpts::default()
    };
    let replication = Replication::local(&replication);
    let stats = state.follow(&replication, &mut sink, &opts).unwrap();
    server.join().unwrap();

    assert_eq!((stats.batches, stats.diffs, stats.sequence), (1, 1, 4));
    let bodies = bodies.lock().unwrap();
    assert!(bodies[0].contains("SELECT ?m"), "{bodies:?}");
    let marker = format!(
        "INSERT DATA {{ osmroot: osmm:applied \"{}:{}:4\" }}",
        applied_before.id,
        applied_before.revision + 1
    );
    assert!(bodies[1].trim_end().ends_with(&marker), "{}", bodies[1]);
    assert!(!tmp.path().join("state").join(HALT).exists());
    assert!(!tmp.path().join("state").join(IN_FLIGHT).exists());
}
