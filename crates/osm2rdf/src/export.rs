//! Making the whole Turtle of the index from the state alone, with no PBF file: `export` writes what `parse` writes for
//! the same data, from the tags, metadata, locations, ways and members that a state made by `init-state` keeps (not
//! one made with `--no-tags`). An index built from it, and the state it was exported from, are then in step: the
//! document ends with the marker that `update` reads (see [`crate::sparql::marker_statement`]), so `update` goes on
//! with the diffs after the state's position.
//!
//! The state is read as one snapshot ([`osmflow_state::State::reader`]) by several threads. Its ID space is cut into
//! ranges, small enough to balance the threads (a worker takes the next range as it finishes one), and scanned in ID
//! order; the statements of an object are written together, but objects come in no particular order. A thread holds
//! at most one batch of statements, and the writer's queue is bounded, so memory does not grow with the data.
//!
//! The state is open in this process alone, as its files are locked: `update` and `catch-up` cannot run on it
//! during an export (they fail with "in use"), and neither can another export.

use std::fs::File;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Instant;

use anyhow::{Context as _, bail};
use clap::Args;
use log::{info, warn};
use osmflow::Member;
use osmflow_state::{Applied, Details, Reader, State, StateStoreError};

use crate::parser::{Statement, stdout_stream};
use crate::render::{self, Options};
use crate::str_builder::StringBuf;
use crate::update::{StateLookup, refuse_updater_files};
use crate::utils::{Element, ElementInfo, Stats};
use crate::writer::Writer;
use crate::{ConvertArgs, STDOUT, rdf, sparql};

/// The IDs of one range of tagged nodes, ways or relations, which one thread scans.
const NODE_SPAN: i64 = 1 << 22;
const WAY_SPAN: i64 = 1 << 20;
const RELATION_SPAN: i64 = 1 << 17;

/// A thread sends its statements to the writer when it has this many bytes of them, or this many objects.
const BATCH_BYTES: usize = 4 << 20;
const BATCH_OBJECTS: usize = 20_000;

/// Arguments of `export`.
#[derive(Args, Debug)]
pub struct ExportArgs {
    /// The state made by `init-state` (with tags, as it is by default), which must be up to date as the index is to be:
    /// run `catch-up` first for a state that is behind. It must not be pending, and have no `halted` or `in-flight`
    /// file. The state's files are locked, so `update` and `catch-up` cannot run on it during the export, and the
    /// export reads one snapshot of it.
    #[arg(long, value_name = "dir")]
    state_dir: PathBuf,
    /// Number of threads that read the state and convert it. Defaults to the number of logical CPUs, less two.
    #[arg(short, long)]
    workers: Option<usize>,
    /// What is made of each object: the flags of `parse`, which `update` must be given as well.
    #[command(flatten)]
    conversion: ConvertArgs,
    /// Where to write the Turtle, uncompressed, as one document: a file, or `-` for stdout (the log and the statistics
    /// go to stderr), which `qlever-index -f - -F ttl -p true` can consume as it is made.
    output: PathBuf,
}

/// One range of IDs of one kind of object.
#[derive(Debug, Clone)]
struct Task {
    element: Element,
    ids: Range<i64>,
}

/// Runs the `export` command, and returns what was written.
pub fn export(args: &ExportArgs) -> anyhow::Result<Stats> {
    refuse_updater_files(&args.state_dir)?;
    let state = State::open(&args.state_dir)
        .with_context(|| format!("opening the state in {}", args.state_dir.display()))?;
    if !state.tags() {
        bail!(
            "the state in {} keeps no tags (it was made with `init-state --no-tags`), so an index cannot be made from it: \
             make the state again from the PBF file, without `--no-tags`",
            args.state_dir.display()
        );
    }
    if state.pending() {
        bail!(
            "the state in {} has a batch that an update left unfinished: run `catch-up` (or `update`) to finish it",
            args.state_dir.display()
        );
    }
    let position = state.position()?;
    let applied = Applied {
        id: position.id,
        revision: position.revision,
        sequence: position.sequence,
    };
    let mut trailer = String::new();
    match position.timestamp {
        Some(time) => {
            // None for a time before 2001, which is not a time of data
            if let Some(modified) = rdf::date_modified_trailer(time.as_millis()) {
                trailer.push_str(&modified);
            }
        }
        None => warn!(
            "The state does not record the time of its position: the index will have no schema:dateModified"
        ),
    }
    trailer.push_str(&sparql::marker_statement(applied));

    let options = args.conversion.options();
    let workers = args.workers.unwrap_or_else(|| {
        thread::available_parallelism()
            .map_or(1, usize::from)
            .saturating_sub(2)
    });
    let workers = workers.max(1);
    let reader = state.reader()?;

    let to_stdout = args.output.as_os_str() == STDOUT;
    let writer = if to_stdout {
        Writer::start_export(stdout_stream()?, trailer)
    } else {
        let file = File::create(&args.output)
            .with_context(|| format!("creating {}", args.output.display()))?;
        Writer::start_export(file, trailer)
    };

    let t = Instant::now();
    let result = tasks(&reader).map_err(anyhow::Error::from).and_then(|tasks| {
        info!(
            "Exporting the state at revision {}, sequence {} with {workers} threads, in {} ranges of IDs",
            position.revision,
            position.sequence,
            tasks.len()
        );
        run(&reader, &tasks, &options, workers, &writer)
    });
    // Wait for the output even if the export failed
    // The document ends with the time and the marker only if every range was exported
    let written = if result.is_ok() {
        writer.finish_complete()
    } else {
        writer.finish()
    };
    let stats = result?;
    written.context("writing the output")?;
    info!("Exported in {:.1?}", t.elapsed());
    Ok(stats)
}

/// The ranges of IDs to scan: relations first, which are the slowest, and nodes last.
fn tasks(reader: &Reader<'_>) -> Result<Vec<Task>, StateStoreError> {
    let mut tasks = Vec::new();
    let kinds: [(Element, i64, Option<i64>); 3] = [
        (
            Element::Relation,
            RELATION_SPAN,
            last_id(|from| Ok(reader.relations_in(from..).next().transpose()?.is_some()))?,
        ),
        (
            Element::Way,
            WAY_SPAN,
            last_id(|from| Ok(reader.ways_in(from..).next().transpose()?.is_some()))?,
        ),
        (
            Element::Node,
            NODE_SPAN,
            last_id(|from| Ok(reader.tagged_nodes_in(from..).next().transpose()?.is_some()))?,
        ),
    ];
    for (element, span, last) in kinds {
        let Some(last) = last else { continue };
        let mut from = 0;
        while from <= last {
            tasks.push(Task {
                element,
                ids: from..from + span,
            });
            from += span;
        }
    }
    Ok(tasks)
}

/// The greatest ID of a kind of object, found by bisection from `any_from`, which tells whether there is an object
/// with an ID of at least the one given. None if there is no object.
fn last_id(
    any_from: impl Fn(i64) -> Result<bool, StateStoreError>,
) -> Result<Option<i64>, StateStoreError> {
    if !any_from(0)? {
        return Ok(None);
    }
    // 0 has an object at or after it; 2^50 has none
    let (mut low, mut high) = (0_i64, 1_i64 << 50);
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if any_from(middle)? {
            low = middle;
        } else {
            high = middle;
        }
    }
    Ok(Some(low))
}

/// Scans every task on `workers` threads, which send their statements to `writer`.
fn run(
    reader: &Reader<'_>,
    tasks: &[Task],
    options: &Options,
    workers: usize,
    writer: &Writer,
) -> anyhow::Result<Stats> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let total = Mutex::new(Stats::default());
    let first_error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let t = Instant::now();
    thread::scope(|scope| {
        for i in 0..workers {
            let worker = || {
                let mut stats = Stats::default();
                let result = work(
                    reader, tasks, options, writer, &next, &failed, &mut stats, t,
                );
                total.lock().unwrap().combine(&stats);
                if let Err(error) = result {
                    failed.store(true, Ordering::Relaxed);
                    first_error.lock().unwrap().get_or_insert(error);
                }
            };
            thread::Builder::new()
                .name(format!("export #{i}"))
                .spawn_scoped(scope, worker)
                .expect("a thread can be spawned");
        }
    });
    if let Some(error) = first_error.into_inner().unwrap() {
        return Err(error);
    }
    Ok(total.into_inner().unwrap())
}

/// One worker: takes tasks until there are none, or another worker has failed.
#[expect(clippy::too_many_arguments, reason = "the shared state of the workers")]
fn work(
    reader: &Reader<'_>,
    tasks: &[Task],
    options: &Options,
    writer: &Writer,
    next: &AtomicUsize,
    failed: &AtomicBool,
    stats: &mut Stats,
    started: Instant,
) -> anyhow::Result<()> {
    let mut out = Outbox::new(writer);
    // A failure for the tests to cause, as a state that cannot be read does: the number of ranges to read before it
    let fail_after = std::env::var("OSM2RDF_TEST_FAIL_EXPORT_AFTER")
        .ok()
        .and_then(|n| n.parse::<usize>().ok());
    loop {
        if failed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let i = next.fetch_add(1, Ordering::Relaxed);
        if fail_after.is_some_and(|n| i >= n) {
            bail!("a failure asked for by OSM2RDF_TEST_FAIL_EXPORT_AFTER");
        }
        let Some(task) = tasks.get(i) else {
            return out.flush();
        };
        match task.element {
            Element::Node => nodes(reader, &task.ids, &mut out, stats, failed)?,
            Element::Way => ways(reader, &task.ids, options, &mut out, stats, failed)?,
            Element::Relation => relations(reader, &task.ids, options, &mut out, stats, failed)?,
        }
        stats.blocks += 1;
        // About every tenth of the ranges
        let step = (tasks.len() / 10).max(1);
        if (i + 1).is_multiple_of(step) {
            info!(
                "Range {} of {} done after {:.1?}",
                i + 1,
                tasks.len(),
                started.elapsed()
            );
        }
    }
}

/// The statements a thread has made and not yet sent.
struct Outbox<'w> {
    writer: &'w Writer,
    statements: Vec<Statement>,
    bytes: usize,
}

impl<'w> Outbox<'w> {
    fn new(writer: &'w Writer) -> Self {
        Self {
            writer,
            statements: Vec::new(),
            bytes: 0,
        }
    }

    fn add(
        &mut self,
        element: Element,
        id: i64,
        info: &ElementInfo,
        text: StringBuf,
    ) -> anyhow::Result<()> {
        self.bytes += text.len();
        self.statements.push(Statement {
            elem: element,
            id,
            ts: info.milli_timestamp,
            val: text,
        });
        if self.bytes >= BATCH_BYTES || self.statements.len() >= BATCH_OBJECTS {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        self.bytes = 0;
        if self.statements.is_empty() {
            return Ok(());
        }
        self.writer
            .send(std::mem::take(&mut self.statements))
            .context("writing the output")
    }
}

/// The tags of an object's details, as the renderers take them.
fn tags(details: &Details) -> impl Iterator<Item = (&str, &str)> + Clone {
    details.tags.iter().map(|(k, v)| (k.as_str(), v.as_str()))
}

fn nodes(
    reader: &Reader<'_>,
    ids: &Range<i64>,
    out: &mut Outbox<'_>,
    stats: &mut Stats,
    failed: &AtomicBool,
) -> anyhow::Result<()> {
    for node in reader.tagged_nodes_in(ids.clone()) {
        if failed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let node = node?;
        let Some(location) = reader.location(node.id)? else {
            warn!("Node {} has tags but no location in the state", node.id);
            continue;
        };
        let info = ElementInfo::from(&node.details.meta);
        match render::node(tags(&node.details), location, &info) {
            Some(text) => {
                stats.added_nodes += 1;
                out.add(Element::Node, node.id, &info, text)?;
            }
            None => stats.skipped_nodes += 1,
        }
    }
    Ok(())
}

fn ways(
    reader: &Reader<'_>,
    ids: &Range<i64>,
    options: &Options,
    out: &mut Outbox<'_>,
    stats: &mut Stats,
    failed: &AtomicBool,
) -> anyhow::Result<()> {
    let lookup = StateLookup::new(reader);
    for way in reader.ways_in(ids.clone()) {
        if failed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let way = way?;
        let details = way
            .details
            .as_ref()
            .context("a way of the state has no tags")?;
        let info = ElementInfo::from(&details.meta);
        let rendered = lookup
            .read(|l| render::way(way.id, tags(details), &way.nodes, l, options, false, &info))?;
        rendered.tally(options, stats);
        stats.added_ways += 1;
        out.add(Element::Way, way.id, &info, rendered.text)?;
    }
    Ok(())
}

fn relations(
    reader: &Reader<'_>,
    ids: &Range<i64>,
    options: &Options,
    out: &mut Outbox<'_>,
    stats: &mut Stats,
    failed: &AtomicBool,
) -> anyhow::Result<()> {
    let lookup = StateLookup::new(reader);
    for relation in reader.relations_in(ids.clone()) {
        if failed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let relation = relation?;
        let details = relation
            .details
            .as_ref()
            .context("a relation of the state has no tags")?;
        let info = ElementInfo::from(&details.meta);
        let members = relation.members.iter().map(|m| Member {
            kind: m.kind,
            id: m.id,
            role: &m.role,
        });
        let rendered = lookup
            .read(|l| render::relation(relation.id, tags(details), members, l, options, &info))?;
        rendered.tally(options, stats);
        stats.added_rels += 1;
        out.add(Element::Relation, relation.id, &info, rendered.text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_id_is_found_by_bisection() {
        for last in [0, 1, 2, 255, 256, 1 << 20, 13_000_000_000] {
            let found = last_id(|from| Ok(from <= last)).unwrap();
            assert_eq!(found, Some(last));
        }
        assert_eq!(last_id(|_| Ok(false)).unwrap(), None);
    }
}
