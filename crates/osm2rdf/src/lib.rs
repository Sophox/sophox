#![doc = include_str!("../README.md")]

use std::path::PathBuf;

use anyhow::bail;
use clap::{ArgAction, Parser, Subcommand, ValueEnum};

pub mod geom;
pub mod parser;
pub mod rdf;
pub mod render;
pub mod str_builder;
pub mod utils;
pub mod way_data;
pub mod wkt;
pub mod writer;

// const PLANET_URL: &str = "https://planet.openstreetmap.org/replication/minute";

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

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Parses a PBF file into multiple .ttl.gz (Turtle files)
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
        /// OSM input PBF file
        input_file: PathBuf,
        /// Output directory
        #[arg(value_parser = parse_outdir)]
        output_dir: PathBuf,
    },
    // /// Download OSM incremental update files and store them as either TTL files or the RDF database.
    // Update {
    //     /// Start updating from this sequence ID. By default, gets it from RDF server.
    //     #[arg(long)]
    //     seqid: Option<i64>,
    //     /// Source of the minute data.
    //     #[arg(long, default_value = PLANET_URL)]
    //     updater_url: String,
    //     /// Maximum size in kB for changes to download at once
    //     #[arg(long, default_value = "10240")]
    //     max_download: usize,
    //     /// Do not modify RDF database.
    //     #[arg(short, long)]
    //     dry_run: bool,
    //     /// Approximate maximum uncompressed file size, in MB, per output file. Only used if destination is a directory.
    //     #[arg(short, long, default_value = "100")]
    //     max_file_size: usize,
    //     /// Either a URL of the RDF database, or a directory with TTL files created with the "parse" command.
    //     #[arg(default_value = "http://localhost:9999/bigdata/namespace/wdq/sparql")]
    //     destination: String,
    // },
}

// enum Foo {
//     /// Host URL to upload data. Default: %(default)s
//     #[arg(
//     long,
//     default_value = "http://localhost:9999/bigdata/namespace/wdq/sparql"
//     )]
//     host: String,
// }

fn parse_outdir(path_str: &str) -> anyhow::Result<PathBuf> {
    let path = PathBuf::from(path_str);
    if !path.is_dir() {
        bail!("Output directory `{path_str}` does not exist")
    }
    Ok(path)
}
