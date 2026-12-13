//! Converting a PBF file into RDF statements, in passes over the file with osmflow:
//!
//! 1. With `add_rel_loc` or `geometry`, a scan of the relations for the IDs of the ways they have as members.
//! 2. The locations of all nodes, loaded into a node store.
//! 3. The nodes and ways, in parallel, with the points and node lists of the wanted ways kept ([`WayData`]); the node
//!    store gives the locations of the ways' nodes.
//! 4. With `add_rel_loc` or `geometry`, the relations, in parallel, which need that data. Without them, they are part
//!    of pass 3.
//!
//! The statements of each object are made by [`render`], which an updater uses as well.

use std::borrow::Cow;
use std::cell::RefCell;
use std::io;
use std::sync::Mutex;
use std::time::Instant;

use anyhow::Context as _;
use log::{info, warn};
use osmflow::nodes::{
    BulkLoad as _, DenseStore, FileStore as _, MemoryStore, NodeStore, PagedStore,
};
use osmflow::{Block, Location, Locator, PbfError, PbfReader, Select, Tags};

use crate::rdf::LatLon;
use crate::render::{self, Lookup};
use crate::str_builder::StringBuf;
use crate::utils::{Element, ElementInfo, Stats};
use crate::way_data::{NodeBatch, WayData};
use crate::writer::Writer;
use crate::{Args, Command, NodeStoreKind, STDOUT, geom};

/// One object, as the text of its statements.
#[derive(Debug)]
pub struct Statement {
    pub elem: Element,
    pub id: i64,
    /// The object's timestamp, in milliseconds since 1970.
    pub ts: i64,
    /// The statements, as `osmm:type "n";`, one per line, the last ending with a `.`
    pub val: StringBuf,
}

/// What a conversion does.
pub type ConvertOptions = render::Options;

type Sink<'a> = dyn Fn(Vec<Statement>) -> io::Result<()> + Sync + 'a;

struct Ctx<'a> {
    opts: ConvertOptions,
    /// The ways that relations need data of.
    ways: &'a WayData,
    stats: &'a Mutex<Stats>,
    sink: &'a Sink<'a>,
}

/// What a thread knows about the file: node locations from the node store, and the data kept of relations' ways.
struct PbfLookup<'a, R> {
    // `Lookup` reads through `&self`, and the locator needs `&mut self` to read
    locator: RefCell<&'a mut Locator<R>>,
    ways: &'a WayData,
}

impl<R: osmflow::nodes::NodeReader> Lookup for PbfLookup<'_, R> {
    fn node(&self, id: i64) -> Option<Location> {
        self.locator.borrow_mut().location(id)
    }

    fn way_nodes(&self, id: i64) -> Option<Cow<'_, [i64]>> {
        self.ways.nodes(id).map(Cow::Owned)
    }

    fn way_point(&self, id: i64) -> Option<LatLon> {
        self.ways.point(id)
    }
}

/// Loads the nodes of a file into the store. A file that is not sorted, or has several versions of its objects, needs
/// the slower way: the last visible version of each node counts.
fn load_nodes<S: NodeStore>(reader: &PbfReader, store: &mut S) -> anyhow::Result<u64> {
    let header = reader.header();
    if !header.is_history() && header.is_sorted() {
        return Ok(reader.load_nodes(store)?);
    }
    info!(
        "The file is not sorted by type and ID, or is a history file: collecting its nodes first"
    );
    let mut nodes: Vec<(u64, Location)> = Vec::new();
    for block in reader.par_ordered(Select::all().without_tags())? {
        for node in block?.nodes() {
            let visible = node.info().is_none_or(|i| i.visible);
            let Ok(id) = u64::try_from(node.id()) else {
                continue;
            };
            if visible {
                nodes.push((
                    id,
                    Location::new(node.decimicro_lat(), node.decimicro_lon()),
                ));
            }
        }
    }
    // The last of a node's versions wins
    nodes.sort_by_key(|n| n.0);
    let mut unique: Vec<(u64, Location)> = Vec::with_capacity(nodes.len());
    for node in nodes {
        match unique.last_mut() {
            Some(last) if last.0 == node.0 => *last = node,
            _ => unique.push(node),
        }
    }
    let mut loader = store.bulk_load()?;
    loader.push_batch(&unique)?;
    loader.finish(0)?;
    Ok(unique.len() as u64)
}

/// The IDs of the ways that relations have as members: with `all`, those of every relation, which geometries need;
/// otherwise only those of the relations that get a location.
fn wanted_ways(reader: &PbfReader, all: bool) -> Result<Vec<i64>, PbfError> {
    let ways = Mutex::new(Vec::new());
    let select = Select::all()
        .without_nodes()
        .without_ways()
        .without_tags()
        .without_metadata();
    reader.par_unordered(select, |block| {
        let mut ids = Vec::new();
        for rel in block.relations() {
            if all || geom::wants_rel_loc(rel.members()) {
                ids.extend(
                    rel.members()
                        .filter(|m| m.kind == osmflow::MemberType::Way)
                        .map(|m| m.id),
                );
            }
        }
        // Many relations share their ways, so most of a block's IDs are the same
        ids.sort_unstable();
        ids.dedup();
        ways.lock().unwrap().extend(ids);
        Ok(())
    })?;
    Ok(ways.into_inner().unwrap())
}

/// Runs all the passes, handing the statements to `sink` a block at a time, in no particular order.
pub fn convert<S>(
    reader: &PbfReader,
    store: &mut S,
    opts: ConvertOptions,
    sink: &Sink<'_>,
) -> anyhow::Result<Stats>
where
    S: NodeStore,
    for<'s> S::Reader<'s>: Send,
{
    // Relations come after every way they use, in a pass of their own, if they need data of ways
    let two_passes = opts.add_rel_loc || opts.geometry;
    if two_passes && reader.header().is_history() {
        warn!(
            "A history file has several versions of ways: relations get the data of the last one that is read, which \
             need not be the latest"
        );
    }
    let t = Instant::now();
    let mut ways = if two_passes {
        let ids = wanted_ways(reader, opts.geometry).context("scanning relations")?;
        let ways = WayData::new(ids, opts.add_rel_loc, opts.geometry);
        info!(
            "{} ways are members of relations, found in {:.1?}",
            ways.len(),
            t.elapsed()
        );
        ways
    } else {
        WayData::new(Vec::new(), false, false)
    };

    if opts.needs_nodes() {
        let t = Instant::now();
        let count = load_nodes(reader, store).context("loading nodes")?;
        info!("Loaded {count} node locations in {:.1?}", t.elapsed());
    }

    let stats = Mutex::default();
    let store: &S = store;
    let t = Instant::now();
    if two_passes {
        let ctx = Ctx {
            opts,
            ways: &ways,
            stats: &stats,
            sink,
        };
        // Every way must have been seen before the first relation, which a file not sorted by type does not promise
        reader.par_resolve(
            Select::all().without_relations(),
            store,
            |block, locator| convert_block(&ctx, &block, locator),
        )?;
        info!("Nodes and ways done in {:.1?}", t.elapsed());
        ways.freeze();
        info!(
            "The points and nodes of {} ways take {:.1} MB",
            ways.len(),
            ways.memory_bytes() as f64 / 1e6
        );
        let ctx = Ctx {
            opts,
            ways: &ways,
            stats: &stats,
            sink,
        };
        let t = Instant::now();
        let rels = Select::all().without_nodes().without_ways();
        reader.par_resolve(rels, store, |block, locator| {
            convert_block(&ctx, &block, locator)
        })?;
        info!("Relations done in {:.1?}", t.elapsed());
    } else {
        let ctx = Ctx {
            opts,
            ways: &ways,
            stats: &stats,
            sink,
        };
        reader.par_resolve(Select::all(), store, |block, locator| {
            convert_block(&ctx, &block, locator)
        })?;
        info!("Converted in {:.1?}", t.elapsed());
    }
    Ok(stats.into_inner().unwrap())
}

fn convert_block<R: osmflow::nodes::NodeReader>(
    ctx: &Ctx<'_>,
    block: &Block<Tags>,
    locator: &mut Locator<R>,
) -> Result<(), PbfError> {
    let mut stats = Stats {
        blocks: 1,
        ..Stats::default()
    };
    let mut out = Vec::new();
    let lookup = PbfLookup {
        locator: RefCell::new(locator),
        ways: ctx.ways,
    };

    for node in block.nodes() {
        let info: ElementInfo = node.info().into();
        if info.is_deleted {
            stats.deleted_nodes += 1;
            continue;
        }
        let loc = Location::new(node.decimicro_lat(), node.decimicro_lon());
        match render::node(node.tags(), loc, &info) {
            Some(val) => {
                stats.added_nodes += 1;
                out.push(statement(Element::Node, node.id(), &info, val));
            }
            None => stats.skipped_nodes += 1,
        }
    }

    let mut refs = Vec::new();
    let mut batch = NodeBatch::default();
    for way in block.ways() {
        let info: ElementInfo = way.info().into();
        if info.is_deleted {
            stats.deleted_ways += 1;
            continue;
        }
        refs.clear();
        refs.extend(way.refs());
        // `--skip-way-geo` leaves the point out of the file, but relations may still use it
        let slot = ctx.ways.slot(way.id());
        let r = render::way(
            way.id(),
            way.tags(),
            &refs,
            &lookup,
            &ctx.opts,
            slot.is_some() && ctx.opts.add_rel_loc,
            &info,
        );
        if let Some(slot) = slot {
            if let Some(Ok(p)) = r.loc {
                ctx.ways.set_point(slot, p);
            }
            ctx.ways.add_nodes(&mut batch, slot, &refs);
        }
        r.tally(&ctx.opts, &mut stats);
        stats.added_ways += 1;
        out.push(statement(Element::Way, way.id(), &info, r.text));
    }
    ctx.ways.commit(&mut batch);

    for rel in block.relations() {
        let info: ElementInfo = rel.info().into();
        if info.is_deleted {
            stats.deleted_rels += 1;
            continue;
        }
        let r = render::relation(
            rel.id(),
            rel.tags(),
            rel.members(),
            &lookup,
            &ctx.opts,
            &info,
        );
        r.tally(&ctx.opts, &mut stats);
        stats.added_rels += 1;
        out.push(statement(Element::Relation, rel.id(), &info, r.text));
    }

    ctx.stats.lock().unwrap().combine(&stats);
    if !out.is_empty() {
        (ctx.sink)(out)?;
    }
    Ok(())
}

fn statement(elem: Element, id: i64, info: &ElementInfo, val: StringBuf) -> Statement {
    Statement {
        elem,
        id,
        ts: info.milli_timestamp,
        val,
    }
}

/// Converts a file into statements, all in memory. For small files, such as tests use.
pub fn convert_to_vec(
    reader: &PbfReader,
    opts: ConvertOptions,
) -> anyhow::Result<(Vec<Statement>, Stats)> {
    let result = Mutex::new(Vec::new());
    let mut store = MemoryStore::new();
    let stats = convert(reader, &mut store, opts, &|batch| {
        result.lock().unwrap().extend(batch);
        Ok(())
    })?;
    Ok((result.into_inner().unwrap(), stats))
}

/// Runs the `parse` command.
pub fn parse(args: Args) -> anyhow::Result<Stats> {
    let Command::Parse {
        workers,
        writers,
        gzip_level,
        input_file,
        output_dir,
        max_file_size,
        node_store,
        node_cache,
        conversion,
    } = args.cmd
    else {
        anyhow::bail!("Only the parse command converts a file");
    };

    let opts = conversion.options();
    let mut reader = PbfReader::open(&input_file)
        .with_context(|| format!("opening {}", input_file.display()))?;
    if let Some(workers) = workers {
        let pool = osmflow::rayon::ThreadPoolBuilder::new()
            .thread_name(|i| format!("parser #{i}"))
            // 0 means a single worker
            .num_threads(workers.max(1))
            .build()?;
        reader = reader.with_pool(std::sync::Arc::new(pool));
    }

    let to_stdout = output_dir.as_os_str() == STDOUT;
    let writer = if to_stdout {
        Writer::start_stream(stdout_stream()?)
    } else {
        Writer::start(
            &output_dir,
            max_file_size * 1024 * 1024,
            writers.max(1),
            gzip_level,
        )
    };
    let sink = |batch| writer.send(batch);

    let result = if !opts.needs_nodes() {
        convert(&reader, &mut MemoryStore::new(), opts, &sink)
    } else {
        match node_store {
            NodeStoreKind::Memory => {
                info!("Keeping node locations in memory");
                convert(&reader, &mut MemoryStore::new(), opts, &sink)
            }
            NodeStoreKind::Paged | NodeStoreKind::Dense => {
                let path = match node_cache {
                    Some(path) => path,
                    None if to_stdout => {
                        anyhow::bail!(
                            "With the output `-` there is no directory: give --node-cache"
                        )
                    }
                    None => output_dir.join("osm2rdf-nodes.cache"),
                };
                info!("Keeping node locations in {}", path.display());
                if node_store == NodeStoreKind::Paged {
                    convert(&reader, &mut PagedStore::open(&path)?, opts, &sink)
                } else {
                    convert(&reader, &mut DenseStore::open(&path)?, opts, &sink)
                }
            }
        }
    };
    // Wait for the files even if the conversion failed, so that none is left half written
    let written = writer.finish();
    let stats = result?;
    written.context("writing the output")?;
    Ok(stats)
}

/// A handle on the process's stdout without the line buffering of `std::io::Stdout`, which the big writes of the
/// stream do not need. Nothing else may write to stdout while it is in use.
pub(crate) fn stdout_stream() -> anyhow::Result<impl io::Write + Send + 'static> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd as _;
        let fd = io::stdout().as_fd().try_clone_to_owned()?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(not(unix))]
    {
        Ok(io::stdout())
    }
}
