//! Converting a PBF file into RDF statements, in passes over the file with osmflow:
//!
//! 1. With `add_rel_loc`, a scan of the relations for the IDs of the ways they have as members.
//! 2. The locations of all nodes, loaded into a node store.
//! 3. The nodes and ways, in parallel, with the points of the wanted ways kept; the node store gives the locations of
//!    the ways' nodes.
//! 4. With `add_rel_loc`, the relations, in parallel, which need those points. Without it, they are part of pass 3.

use std::io;
use std::sync::Mutex;
use std::time::Instant;

use anyhow::Context as _;
use log::info;
use osmflow::nodes::{BulkLoad as _, FileStore as _, MemoryStore, NodeStore};
use osmflow::{
    Block, Location, Locator, PbfError, PbfReader, Select, Tags,
    nodes::{DenseStore, PagedStore},
};

use crate::geom::{self, WayPoints};
use crate::rdf::{self, LatLon};
use crate::str_builder::StringBuf;
use crate::utils::{Element, ElementInfo, Stats};
use crate::writer::Writer;
use crate::{Args, Command, NodeStoreKind};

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
#[derive(Debug, Clone, Copy)]
pub struct ConvertOptions {
    /// Gives ways an `osmm:loc`, a point on the way.
    pub way_geo: bool,
    /// Gives relations an `osmm:loc`, as `updateRelLoc.py` does.
    pub add_rel_loc: bool,
}

impl ConvertOptions {
    /// Whether node locations are looked up at all.
    pub fn needs_nodes(&self) -> bool {
        self.way_geo || self.add_rel_loc
    }
}

type Sink<'a> = dyn Fn(Vec<Statement>) -> io::Result<()> + Sync + 'a;

struct Ctx<'a> {
    opts: ConvertOptions,
    /// The ways that relations need the points of.
    way_points: &'a WayPoints,
    stats: Mutex<Stats>,
    sink: &'a Sink<'a>,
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

/// The IDs of the ways that relations that get a location have as members.
fn wanted_ways(reader: &PbfReader) -> Result<Vec<i64>, PbfError> {
    let ways = Mutex::new(Vec::new());
    let select = Select::all()
        .without_nodes()
        .without_ways()
        .without_tags()
        .without_metadata();
    reader.par_unordered(select, |block| {
        let mut ids = Vec::new();
        for rel in block.relations() {
            if geom::wants_rel_loc(rel.members()) {
                ids.extend(
                    rel.members()
                        .filter(|m| m.kind == osmflow::MemberType::Way)
                        .map(|m| m.id),
                );
            }
        }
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
    let t = Instant::now();
    let way_points = if opts.add_rel_loc {
        let ids = wanted_ways(reader).context("scanning relations")?;
        let points = WayPoints::new(ids);
        info!(
            "{} ways are members of relations, found in {:.1?}",
            points.len(),
            t.elapsed()
        );
        points
    } else {
        WayPoints::new(Vec::new())
    };

    if opts.needs_nodes() {
        let t = Instant::now();
        let count = load_nodes(reader, store).context("loading nodes")?;
        info!("Loaded {count} node locations in {:.1?}", t.elapsed());
    }

    let ctx = Ctx {
        opts,
        way_points: &way_points,
        stats: Mutex::default(),
        sink,
    };
    let store: &S = store;
    let t = Instant::now();
    if opts.add_rel_loc {
        // Every way must have been seen before the first relation, which a file not sorted by type does not promise
        reader.par_resolve(
            Select::all().without_relations(),
            store,
            |block, locator| convert_block(&ctx, &block, locator),
        )?;
        info!("Nodes and ways done in {:.1?}", t.elapsed());
        let t = Instant::now();
        let rels = Select::all().without_nodes().without_ways();
        reader.par_resolve(rels, store, |block, locator| {
            convert_block(&ctx, &block, locator)
        })?;
        info!("Relations done in {:.1?}", t.elapsed());
    } else {
        reader.par_resolve(Select::all(), store, |block, locator| {
            convert_block(&ctx, &block, locator)
        })?;
        info!("Converted in {:.1?}", t.elapsed());
    }
    Ok(ctx.stats.into_inner().unwrap())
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

    for node in block.nodes() {
        let info: ElementInfo = node.info().into();
        if info.is_deleted {
            stats.deleted_nodes += 1;
            continue;
        }
        let loc = Location::new(node.decimicro_lat(), node.decimicro_lon());
        let loc = LatLon {
            lat: loc.lat_degrees(),
            lon: loc.lon_degrees(),
        };
        match rdf::node(node.tags(), loc, &info) {
            Some(val) => {
                stats.added_nodes += 1;
                out.push(statement(Element::Node, node.id(), &info, val));
            }
            None => stats.skipped_nodes += 1,
        }
    }

    for way in block.ways() {
        let info: ElementInfo = way.info().into();
        if info.is_deleted {
            stats.deleted_ways += 1;
            continue;
        }
        let want_point = ctx.way_points.wants(way.id());
        let loc = if ctx.opts.way_geo || want_point {
            let loc = geom::way_loc(locator, &way);
            if let Ok(p) = loc {
                ctx.way_points.set(way.id(), p);
            }
            Some(loc)
        } else {
            None
        };
        // `--skip-way-geo` leaves the point out of the file, but relations may still use it
        let written = if ctx.opts.way_geo { loc } else { None };
        if let Some(Err(_)) = written {
            stats.way_loc_errors += 1;
        }
        let val = rdf::way(way.id(), way.tags(), geom::is_closed(&way), written, &info);
        stats.added_ways += 1;
        out.push(statement(Element::Way, way.id(), &info, val));
    }

    for rel in block.relations() {
        let info: ElementInfo = rel.info().into();
        if info.is_deleted {
            stats.deleted_rels += 1;
            continue;
        }
        let loc = if ctx.opts.add_rel_loc {
            geom::relation_loc(rel.members(), locator, ctx.way_points)
        } else {
            None
        };
        if loc.is_some() {
            stats.rel_locs += 1;
        }
        let val = rdf::relation(rel.tags(), rel.members(), loc, &info);
        stats.added_rels += 1;
        out.push(statement(Element::Relation, rel.id(), &info, val));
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
        input_file,
        output_dir,
        max_file_size,
        node_store,
        node_cache,
        skip_way_geo,
        add_rel_loc,
    } = args.cmd;

    let opts = ConvertOptions {
        way_geo: !skip_way_geo,
        add_rel_loc,
    };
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

    let writer = Writer::start(&output_dir, max_file_size * 1024 * 1024, writers.max(1));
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
                let path = node_cache.unwrap_or_else(|| output_dir.join("osm2rdf-nodes.cache"));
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
    written?;
    Ok(stats)
}
