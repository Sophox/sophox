#![doc = include_str!("../README.md")]

use std::path::PathBuf;

use anyhow::bail;
use clap::{ArgAction, Parser, Subcommand, ValueEnum};

pub mod export;
pub mod geom;
pub mod parser;
pub mod rdf;
pub mod render;
pub mod sparql;
pub mod str_builder;
pub mod update;
pub mod utils;
pub mod way_data;
pub mod wiki;
pub mod wkt;
pub mod writer;

#[derive(Parser, Debug)]
#[command(about, version)]
pub struct Args {
    /// Enable verbose output.
    #[arg(short, long)]
    #[allow(dead_code)]
    pub verbose: bool,

    #[command(subcommand)]
    pub cmd: Command,
}

/// Where the locations of nodes are kept, for the ways and relations that need them.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeStoreKind {
    /// A file of about 5 bytes per node, 55 GB for the planet, that takes memory for what it uses. For any size.
    Paged,
    /// A sparse file of 8 bytes for every node ID, 107 GB for the planet: the fastest to read, if it fits in memory.
    Dense,
    /// A hash map in memory, about 30 bytes per node: for small extracts.
    Memory,
}

/// What is made of each object. `update` must be given the flags the index it keeps current was converted with.
#[derive(clap::Args, Debug, Clone, Copy)]
pub struct ConvertArgs {
    /// Do not give ways and relations a full geometry (a `geo:hasGeometry` node with a WKT polygon, line or
    /// collection). The node lists of relations' member ways are then not kept in memory, but with `--add-rel-loc`
    /// their points still are.
    #[arg(long)]
    skip_geometry: bool,
    /// Leave out a geometry whose WKT is longer than this many bytes, and count it as `geometry_too_large`.
    /// By default none is left out, however large: country boundaries are among the largest and most useful.
    #[arg(long, value_name = "bytes")]
    max_geometry_bytes: Option<usize>,
    /// Do not give ways an `osmm:loc`, a point on the way. This leaves out loading node locations, unless
    /// `--add-rel-loc` needs them.
    #[arg(long)]
    skip_way_geo: bool,
    /// Give relations an `osmm:loc`, the centroid of the locations of their member nodes and the points of their
    /// member ways, as `updateRelLoc.py` does. Relations with relation members get none.
    #[arg(
        long,
        default_value_t = true,
        action = ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_name = "bool"
    )]
    add_rel_loc: bool,
}

impl ConvertArgs {
    /// The options of the conversion these flags ask for.
    pub fn options(&self) -> render::Options {
        render::Options {
            way_geo: !self.skip_way_geo,
            add_rel_loc: self.add_rel_loc,
            geometry: !self.skip_geometry,
            max_geometry_bytes: self.max_geometry_bytes.unwrap_or(usize::MAX),
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Parses a PBF file into multiple .ttl.gz (Turtle files), or, with `-` as the output, into one uncompressed
    /// Turtle stream on stdout, which a reader such as `qlever-index -f - -F ttl -p true` can consume as it is made.
    /// In stream mode `--max-file-size`, `--writers` and `--gzip-level` do nothing, and the log and the final
    /// statistics go to stderr.
    Parse {
        /// Approximate maximum uncompressed file size, in MB, per output file.
        #[arg(short, long, default_value = "100")]
        max_file_size: usize,
        /// Number of threads that read and convert the file, or 0 for just one. Defaults to the number of logical
        /// CPUs, less two.
        #[arg(short, long)]
        workers: Option<usize>,
        /// Number of threads that compress and write the output files.
        #[arg(long, default_value = "4")]
        writers: usize,
        /// The gzip compression level of the output files, 0 to 9. On a US extract, level 1 converted about
        /// 20% faster than 3, to files a third larger.
        #[arg(long, default_value = "3", value_parser = clap::value_parser!(u32).range(0..=9))]
        gzip_level: u32,
        /// Where node locations are kept while the file is converted.
        #[arg(short = 's', long, value_enum, default_value = "paged")]
        node_store: NodeStoreKind,
        /// The file of the `paged` and `dense` node stores, which stays after the run. Defaults to
        /// `osm2rdf-nodes.cache` in the output directory. A store that is already loaded is not reused.
        #[arg(short = 'c', long, value_name = "file")]
        node_cache: Option<PathBuf>,
        #[command(flatten)]
        conversion: ConvertArgs,
        /// OSM input PBF file
        input_file: PathBuf,
        /// Output directory, or `-` for stdout (a file or FIFO opened as stdout does too). With `-`, the node store
        /// needs `--node-cache`, as there is no directory to keep its file in.
        #[arg(value_parser = parse_outdir)]
        output_dir: PathBuf,
    },
    /// Makes the state that `update` keeps current, from the PBF file the index was made from. The state has the
    /// locations of all nodes, the nodes of ways and the members of relations, and the tags and metadata of all
    /// objects, which `export` needs; with `--no-tags` it has no tags, which QLever has.
    InitState(update::InitStateArgs),
    /// Applies the minutely replication diffs to the state and to QLever, and keeps doing it as new diffs come. Only
    /// one `update` runs on a state, and it must be the only user of the state's files.
    Update(update::UpdateArgs),
    /// Applies the replication diffs to the state alone, until it is up to date, with no QLever: to bring a new state
    /// to the present before an index is exported from it. Only for a state that no running index follows: it moves the
    /// state past the point its index is at, which `update` then refuses.
    CatchUp(update::CatchUpArgs),
    /// Writes the whole index as Turtle from the state alone, with no PBF file: what `parse` writes for the same data,
    /// and the marker that makes `update` go on with the next diff. The state must keep tags (the default of
    /// `init-state`), and be up to date (see `catch-up`). The state's files are locked while it runs.
    Export(export::ExportArgs),
    /// Keep the OSM wiki's Wikibase items and properties (`osmd:`) in QLever (see [`wiki`]).
    Wiki(wiki::WikiArgs),
}

/// The output that stands for stdout.
pub const STDOUT: &str = "-";

fn parse_outdir(path_str: &str) -> anyhow::Result<PathBuf> {
    let path = PathBuf::from(path_str);
    if path_str != STDOUT && !path.is_dir() {
        bail!("Output directory `{path_str}` does not exist")
    }
    Ok(path)
}
