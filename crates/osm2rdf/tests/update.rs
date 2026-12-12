//! The requests that `osm2rdf update` sends, from the update fixtures: a real state, made from a fixture's old PBF, and
//! its replication diffs. What QLever does with them is for `scripts/e2e.sh`.

use std::convert::Infallible;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::Parser as _;
use flate2::Compression;
use flate2::write::GzEncoder;
use osm2rdf::ConvertArgs;
use osm2rdf::render::Options;
use osm2rdf::update::render_batch;
use osmflow_state::osmflow::osc::Replication;
use osmflow_state::{Applied, Batch, FollowOpts, ImportOpts, Sink, State, StateBuilder};
use tempfile::TempDir;

/// What `osm2rdf update` renders with when it is given no conversion flags.
fn options() -> Options {
    #[derive(clap::Parser)]
    struct NoFlags {
        #[command(flatten)]
        conversion: ConvertArgs,
    }
    NoFlags::parse_from(["update"]).conversion.options()
}

/// Keeps the requests it is sent, and the marker of the last, as QLever does.
#[derive(Default)]
struct Recorder {
    requests: Vec<String>,
    applied: Option<Applied>,
}

impl Sink for Recorder {
    type Error = Infallible;

    fn applied(&mut self) -> Result<Option<Applied>, Infallible> {
        Ok(self.applied)
    }

    fn apply(&mut self, batch: &Batch<'_>) -> Result<(), Infallible> {
        self.requests
            .push(render_batch(batch, &options()).expect("the state can be read"));
        self.applied = Some(Applied {
            id: batch.id,
            revision: batch.revision,
            sequence: *batch.sequences.end(),
        });
        Ok(())
    }
}

/// The requests of the diffs of a scenario, `max_diffs` to a batch, and the state's id.
fn requests(scenario: &str, max_diffs: u64) -> (Vec<String>, i64, TempDir) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/update");
    let scenario = dir.join(scenario);
    let tmp = TempDir::new().unwrap();
    let replication_dir = tmp.path().join("replication");
    copy_gzipped(&scenario.join("replication"), &replication_dir);
    let replication = Replication::local(&replication_dir);

    let state_dir = tmp.path().join("state");
    let opts = ImportOpts {
        tags: false,
        // The PBF has no header to say which diff it is up to; each scenario's is the first
        sequence: Some(1),
        ..ImportOpts::default()
    };
    StateBuilder::import(
        &state_dir,
        scenario.join("old.osm.pbf"),
        Some(&replication),
        &opts,
    )
    .unwrap();
    let mut state = State::open(&state_dir).unwrap();

    let mut sink = Recorder::default();
    let opts = FollowOpts {
        once: true,
        max_diffs,
        ..FollowOpts::default()
    };
    state.follow(&replication, &mut sink, &opts).unwrap();
    let id = sink.applied.expect("a batch was applied").id;
    (sink.requests, id, tmp)
}

/// Copies a replication directory, with its `.osc` files gzipped as a server serves them.
fn copy_gzipped(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let (from, name) = (entry.as_ref().unwrap().path(), entry.unwrap().file_name());
        if from.is_dir() {
            copy_gzipped(&from, &to.join(&name));
        } else if from.extension().is_some_and(|e| e == "osc") {
            let mut gz = GzEncoder::new(
                fs::File::create(to.join(format!("{}.gz", name.to_string_lossy()))).unwrap(),
                Compression::default(),
            );
            gz.write_all(&fs::read(&from).unwrap()).unwrap();
            gz.finish().unwrap();
        } else {
            fs::copy(&from, to.join(&name)).unwrap();
        }
    }
}

#[test]
fn a_batch_is_one_request_that_ends_with_its_marker() {
    let (requests, id, _tmp) = requests("basic", 60);
    let [request] = &requests[..] else {
        panic!("{} requests", requests.len())
    };
    // Node 12, way 104 and relation 205 are deleted by the diff, which is the second of the stream
    let deleted = request
        .lines()
        .find(|l| l.starts_with("DELETE { ?s ?p ?o } WHERE { VALUES ?s"))
        .unwrap();
    for gone in ["osmnode:12", "osmway:104", "osmrel:205"] {
        assert!(deleted.split_whitespace().any(|t| t == gone), "{deleted}");
    }
    let marker = format!("INSERT DATA {{ osmroot: osmm:applied \"{id}:2:2\" }}");
    assert!(request.trim_end().ends_with(&marker), "{request}");
    let modified = request.find("schema:dateModified").unwrap();
    assert!(
        modified < request.find("osmm:applied").unwrap(),
        "{request}"
    );
    assert_eq!(request.matches("osmm:applied").count(), 2, "{request}");
}

#[test]
fn each_batch_has_the_revision_of_its_last_diff() {
    let (requests, id, _tmp) = requests("sequence", 1);
    assert_eq!(requests.len(), 3);
    for (i, request) in requests.iter().enumerate() {
        // Each diff is a batch of its own, so the revision and the sequence advance together
        let marker = format!("\"{id}:{0}:{0}\"", i + 2);
        assert!(request.contains(&marker), "{marker} in {request}");
    }
}

#[test]
fn diffs_in_one_batch_are_merged() {
    let (merged, _, _tmp) = requests("sequence", 60);
    assert_eq!(merged.len(), 1);
}
